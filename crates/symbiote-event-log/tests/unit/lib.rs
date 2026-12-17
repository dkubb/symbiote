use std::collections::BTreeSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};

use proptest::prelude::*;

use super::{CausalDepth, EventCapacity, LocalSeq, ProducerId};

#[test]
fn producer_id_accepts_bounds_and_rejects_zero() {
    const MIN_ID: ProducerId = ProducerId::const_new::<1>();
    const MAX_ID: ProducerId = ProducerId::const_new::<65_535>();

    assert_eq!(ProducerId::try_from_u16(0), None);
    assert_eq!(ProducerId::try_from_u16(1), Some(MIN_ID));
    assert_eq!(NonZeroU16::new(1).map(ProducerId::try_new), Some(Ok(MIN_ID)));
    assert_eq!(MIN_ID.as_u16(), 1);
    assert_eq!(ProducerId::try_from_u16(u16::MAX), Some(MAX_ID));
    assert_eq!(NonZeroU16::new(u16::MAX).map(ProducerId::try_new), Some(Ok(MAX_ID)));
    assert_eq!(MAX_ID.as_u16(), u16::MAX);
    assert!(MIN_ID < MAX_ID);
    assert_eq!(MIN_ID.cmp(&MAX_ID), std::cmp::Ordering::Less);
    assert_ne!(format!("{MIN_ID:?}"), "");

    let mut set = BTreeSet::new();
    assert!(set.insert(MIN_ID));
    assert!(set.insert(MAX_ID));

    let mut hasher_a = DefaultHasher::new();
    MIN_ID.hash(&mut hasher_a);
    let mut hasher_b = DefaultHasher::new();
    ProducerId::const_new::<1>().hash(&mut hasher_b);
    assert_eq!(hasher_a.finish(), hasher_b.finish());
}

#[test]
fn producer_id_parses_decimal_strings() {
    const FIRST: ProducerId = ProducerId::const_new::<1>();
    assert_eq!("1".parse::<ProducerId>(), Ok(FIRST));
    assert!("0".parse::<ProducerId>().is_err());
    assert!("bad".parse::<ProducerId>().is_err());
}

#[cfg(feature = "serde")]
#[test]
fn producer_id_serde_round_trips_and_rejects_zero() -> Result<(), Box<dyn std::error::Error>> {
    let id = ProducerId::const_new::<42>();
    let json = serde_json::to_string(&id)?;
    assert_eq!(json, "42");
    let decoded: ProducerId = serde_json::from_str(&json)?;
    assert_eq!(decoded, id);
    assert!(serde_json::from_str::<ProducerId>("0").is_err());
    Ok(())
}

proptest! {
    #[test]
    fn producer_id_round_trips_nonzero_u16(raw in 1u16..=u16::MAX) {
        prop_assert_eq!(ProducerId::try_from_u16(raw).map(ProducerId::as_u16), Some(raw));
    }

    #[test]
    fn local_seq_round_trips_positive_i64_range(raw in 1u64..=9_223_372_036_854_775_807u64) {
        prop_assert_eq!(LocalSeq::try_from_u64(raw).map(LocalSeq::as_u64), Some(raw));
    }
}

#[test]
fn local_seq_enforces_bounds_and_increments() {
    const FIRST: LocalSeq = LocalSeq::const_new::<1>();
    const SECOND: LocalSeq = LocalSeq::const_new::<2>();
    const MAX_SEQ: LocalSeq = LocalSeq::const_new::<9_223_372_036_854_775_807>();

    assert_eq!(LocalSeq::try_from_u64(0), None);
    assert_eq!(LocalSeq::try_from_u64(9_223_372_036_854_775_808), None);
    assert!(
        NonZeroU64::new(9_223_372_036_854_775_808).is_some_and(|nz| LocalSeq::try_new(nz).is_err())
    );
    assert_eq!(LocalSeq::try_from_u64(1), Some(FIRST));
    assert_eq!(NonZeroU64::new(1).map(LocalSeq::try_new), Some(Ok(FIRST)));
    assert_eq!(FIRST.as_u64(), 1);
    assert_eq!(FIRST.next(), Some(SECOND));
    assert_eq!(MAX_SEQ.next(), None);
    assert_eq!(FIRST.cmp(&MAX_SEQ), std::cmp::Ordering::Less);
    assert_ne!(format!("{FIRST:?}"), "");
    assert_eq!("1".parse::<LocalSeq>(), Ok(FIRST));
    assert!("0".parse::<LocalSeq>().is_err());
    assert!("bad".parse::<LocalSeq>().is_err());

    let mut hasher_a = DefaultHasher::new();
    FIRST.hash(&mut hasher_a);
    let mut hasher_b = DefaultHasher::new();
    LocalSeq::const_new::<1>().hash(&mut hasher_b);
    assert_eq!(hasher_a.finish(), hasher_b.finish());

    assert_eq!(CausalDepth::ZERO.as_u16(), 0);
    assert_eq!(CausalDepth::MAX.as_u16(), u16::MAX);
}

#[test]
fn event_capacity_enforces_positive_bounds_and_two_x_watermark() {
    assert_eq!(EventCapacity::MIN.as_u32(), 1);
    assert_eq!(EventCapacity::MIN.as_usize(), 1);
    assert_eq!(EventCapacity::EXPECTED_WORST_CASE.as_u32(), 32_768);
    assert_eq!(EventCapacity::EXPECTED_WORST_CASE.as_usize(), 32_768);
    assert_eq!(EventCapacity::MAX.as_u32(), 65_536);
    assert_eq!(EventCapacity::MAX.as_usize(), 65_536);

    assert_eq!(EventCapacity::try_from_u32(0), None);
    assert_eq!(EventCapacity::try_from_u32(1), Some(EventCapacity::MIN));
    assert_eq!(EventCapacity::try_from_u32(32_768), Some(EventCapacity::EXPECTED_WORST_CASE));
    assert_eq!(EventCapacity::try_from_u32(65_536), Some(EventCapacity::MAX));
    assert_eq!(EventCapacity::try_from_u32(65_537), None);

    assert_eq!(EventCapacity::try_from_usize(0), None);
    assert_eq!(EventCapacity::try_from_usize(1), Some(EventCapacity::MIN));
    assert_eq!(EventCapacity::try_from_usize(65_536), Some(EventCapacity::MAX));
    assert_eq!(EventCapacity::try_from_usize(65_537), None);
    assert_eq!(EventCapacity::try_from_usize(usize::MAX), None);

    assert_eq!(NonZeroU32::new(1).map(EventCapacity::try_new), Some(Ok(EventCapacity::MIN)));
    assert_eq!(NonZeroU32::new(65_536).map(EventCapacity::try_new), Some(Ok(EventCapacity::MAX)));
    assert!(NonZeroU32::new(65_537).is_some_and(|nz| EventCapacity::try_new(nz).is_err()));
    assert_eq!("1".parse::<EventCapacity>(), Ok(EventCapacity::MIN));
    assert_eq!("65536".parse::<EventCapacity>(), Ok(EventCapacity::MAX));
    assert!("0".parse::<EventCapacity>().is_err());
    assert!("65537".parse::<EventCapacity>().is_err());
    assert!("bad".parse::<EventCapacity>().is_err());
    assert!(EventCapacity::MIN < EventCapacity::MAX);

    let mut hasher_a = DefaultHasher::new();
    EventCapacity::MAX.hash(&mut hasher_a);
    let mut hasher_b = DefaultHasher::new();
    EventCapacity::const_new::<65_536>().hash(&mut hasher_b);
    assert_eq!(hasher_a.finish(), hasher_b.finish());
}

#[cfg(feature = "serde")]
#[test]
fn event_capacity_serde_round_trips_and_rejects_invalid_and_wrong_types()
-> Result<(), Box<dyn std::error::Error>> {
    for (cap, expected_json) in [
        (EventCapacity::MIN, "1"),
        (EventCapacity::EXPECTED_WORST_CASE, "32768"),
        (EventCapacity::MAX, "65536"),
    ] {
        let json = serde_json::to_string(&cap)?;
        assert_eq!(json, expected_json);
        let decoded: EventCapacity = serde_json::from_str(&json)?;
        assert_eq!(decoded, cap);
    }
    for invalid in ["0", "65537", "-1", "\"1\"", "null", "true", "{}", "[]"] {
        assert!(
            serde_json::from_str::<EventCapacity>(invalid).is_err(),
            "expected EventCapacity to reject `{invalid}`"
        );
    }
    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn local_seq_serde_round_trips_and_rejects_out_of_bounds() -> Result<(), Box<dyn std::error::Error>>
{
    let seq = LocalSeq::const_new::<99>();
    let json = serde_json::to_string(&seq)?;
    assert_eq!(json, "99");
    let decoded: LocalSeq = serde_json::from_str(&json)?;
    assert_eq!(decoded, seq);
    assert!(serde_json::from_str::<LocalSeq>("0").is_err());
    assert!(serde_json::from_str::<LocalSeq>("9223372036854775808").is_err());
    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn event_log_wire_types_deny_unknown_fields() {
    assert!(
        serde_json::from_str::<crate::EventLogIdSnapshot>(
            r#"{"accepted":[],"rejected":[],"extra":true}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<crate::Proposal<u8>>(
            r#"{"id":{"producer":1,"seq":1},"payload":1,"diagnostic":null,"extra":1}"#
        )
        .is_err()
    );
    assert!(
            serde_json::from_str::<crate::Refusal<u8>>(
                r#"{"NonMonotonicProducerCause":{"proposed":{"producer":1,"seq":1},"cause":{"producer":1,"seq":2},"extra":1}}"#
            )
            .is_err()
        );
    assert!(serde_json::from_str::<crate::EventId>("[1,1]").is_err());
}

#[cfg(feature = "serde")]
#[derive(Debug)]
struct CompactSerError;

#[cfg(feature = "serde")]
impl core::fmt::Display for CompactSerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("compact ser error")
    }
}

#[cfg(feature = "serde")]
impl core::error::Error for CompactSerError {}

#[cfg(feature = "serde")]
impl serde::ser::Error for CompactSerError {
    fn custom<T: core::fmt::Display>(_msg: T) -> Self {
        Self
    }
}

#[cfg(feature = "serde")]
struct CompactStruct {
    fields: usize,
    fail_at: Option<usize>,
}

#[cfg(feature = "serde")]
impl serde::ser::SerializeStruct for CompactStruct {
    type Ok = usize;
    type Error = CompactSerError;

    fn serialize_field<T: ?Sized + serde::Serialize>(
        &mut self,
        _key: &'static str,
        _value: &T,
    ) -> Result<(), CompactSerError> {
        use serde::ser::Error as _;

        if self.fail_at == Some(self.fields) {
            return Err(CompactSerError::custom("field error"));
        }
        self.fields += 1;
        Ok(())
    }

    fn end(self) -> Result<usize, CompactSerError> {
        Ok(self.fields)
    }
}

#[cfg(feature = "serde")]
struct CompactSerializer {
    fail_at: Option<usize>,
}

#[cfg(feature = "serde")]
impl serde::ser::Serializer for CompactSerializer {
    type Ok = usize;
    type Error = CompactSerError;
    type SerializeSeq = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTuple = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTupleStruct = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTupleVariant = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeMap = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeStruct = CompactStruct;
    type SerializeStructVariant = serde::ser::Impossible<usize, CompactSerError>;

    fn is_human_readable(&self) -> bool {
        false
    }
    fn serialize_bool(self, _: bool) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i8(self, _: i8) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i16(self, _: i16) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i32(self, _: i32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i64(self, _: i64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u8(self, _: u8) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u16(self, _: u16) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u32(self, _: u32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u64(self, _: u64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_f32(self, _: f32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_f64(self, _: f64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_char(self, _: char) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_str(self, _: &str) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_bytes(self, _: &[u8]) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_none(self) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_some<T: ?Sized + serde::Serialize>(self, _: &T) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit(self) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: &T,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, CompactSerError> {
        if self.fail_at == Some(usize::MAX) {
            return Err(CompactSerError);
        }
        Ok(CompactStruct { fields: 0, fail_at: self.fail_at })
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, CompactSerError> {
        Err(CompactSerError)
    }
}

#[cfg(feature = "serde")]
mod event_id {
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use super::super::super::CompactSerializer;

            #[test]
            fn serializes_as_compact_struct_and_propagates_errors() {
                if let Ok(id) = crate::EventId::try_new(1, 1) {
                    assert_eq!(
                        serde::Serialize::serialize(&id, CompactSerializer { fail_at: None }).ok(),
                        Some(2)
                    );
                    for fail in [0, 1, usize::MAX] {
                        assert!(
                            serde::Serialize::serialize(
                                &id,
                                CompactSerializer { fail_at: Some(fail) }
                            )
                            .is_err()
                        );
                    }
                }
            }
        }
    }
}
