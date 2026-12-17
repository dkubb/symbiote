use core::num::{NonZeroU8, NonZeroU16};
use core::str::FromStr;

use proptest::prelude::*;
use verin::ClosedSet;

use super::{ExitOutputFanout, GuardTag, PlaceId, PortKind, TransitionId, WorkflowEndpoints};

#[test]
fn place_id_accepts_bounds_and_rejects_outside() {
    let min = PlaceId::const_new::<1>();
    let max = PlaceId::const_new::<4096>();
    assert_eq!(min.as_inner().get(), 1);
    assert_eq!(min.as_u16(), 1);
    assert_eq!(NonZeroU16::new(1).map(PlaceId::try_new), Some(Ok(min)));
    assert_eq!(NonZeroU16::new(4096).map(PlaceId::try_new), Some(Ok(max)));
    assert_eq!(NonZeroU16::new(1).map(PlaceId::try_from), Some(Ok(min)));
    assert_eq!(PlaceId::try_from_u16(1), Some(min));
    assert_eq!(PlaceId::try_from_u16(4096), Some(max));
    assert_eq!(PlaceId::try_from_u16(0), None);
    assert_eq!(PlaceId::try_from_u16(4097), None);
    assert_eq!(PlaceId::from_str("1"), Ok(min));
    assert!(PlaceId::from_str("0").is_err());
    assert!(PlaceId::from_str("bad").is_err());
    assert_eq!(max.into_inner().get(), 4096);
    assert_eq!(max.as_u16(), 4096);
    assert!(NonZeroU16::new(4097).is_some_and(|nz| PlaceId::try_new(nz).is_err()));
}

#[test]
fn transition_id_accepts_bounds_and_rejects_outside() {
    let min = TransitionId::const_new::<1>();
    let max = TransitionId::const_new::<4096>();
    assert_eq!(min.as_inner().get(), 1);
    assert_eq!(min.as_u16(), 1);
    assert_eq!(NonZeroU16::new(1).map(TransitionId::try_new), Some(Ok(min)));
    assert_eq!(NonZeroU16::new(4096).map(TransitionId::try_new), Some(Ok(max)));
    assert_eq!(NonZeroU16::new(1).map(TransitionId::try_from), Some(Ok(min)));
    assert_eq!(TransitionId::try_from_u16(1), Some(min));
    assert_eq!(TransitionId::try_from_u16(4096), Some(max));
    assert_eq!(TransitionId::try_from_u16(0), None);
    assert_eq!(TransitionId::try_from_u16(4097), None);
    assert_eq!(TransitionId::from_str("1"), Ok(min));
    assert!(TransitionId::from_str("0").is_err());
    assert!(TransitionId::from_str("bad").is_err());
    assert_eq!(max.into_inner().get(), 4096);
    assert_eq!(max.as_u16(), 4096);
    assert!(NonZeroU16::new(4097).is_some_and(|nz| TransitionId::try_new(nz).is_err()));
}

#[test]
fn guard_tag_accepts_bounds_and_rejects_outside() {
    let min = GuardTag::const_new::<1>();
    let max = GuardTag::const_new::<1024>();
    assert_eq!(min.as_inner().get(), 1);
    assert_eq!(min.as_u16(), 1);
    assert_eq!(NonZeroU16::new(1).map(GuardTag::try_new), Some(Ok(min)));
    assert_eq!(NonZeroU16::new(1024).map(GuardTag::try_new), Some(Ok(max)));
    assert_eq!(NonZeroU16::new(1).map(GuardTag::try_from), Some(Ok(min)));
    assert_eq!(GuardTag::try_from_u16(1), Some(min));
    assert_eq!(GuardTag::try_from_u16(1024), Some(max));
    assert_eq!(GuardTag::try_from_u16(0), None);
    assert_eq!(GuardTag::try_from_u16(1025), None);
    assert_eq!(GuardTag::from_str("1"), Ok(min));
    assert!(GuardTag::from_str("0").is_err());
    assert!(GuardTag::from_str("bad").is_err());
    assert_eq!(max.into_inner().get(), 1024);
    assert_eq!(max.as_u16(), 1024);
    assert!(NonZeroU16::new(1025).is_some_and(|nz| GuardTag::try_new(nz).is_err()));
}

#[test]
fn port_kind_round_trips_wire_strings() {
    assert_eq!(PortKind::members(), &[PortKind::Dependency, PortKind::Control]);
    assert_eq!(PortKind::Dependency.as_str(), "dependency");
    assert_eq!(PortKind::Control.as_str(), "control");
    assert_eq!(PortKind::parse("dependency"), Ok(PortKind::Dependency));
    assert_eq!(PortKind::parse("control"), Ok(PortKind::Control));
    assert_eq!(PortKind::from_str("dependency"), Ok(PortKind::Dependency));
    assert_eq!(PortKind::from_str("control"), Ok(PortKind::Control));
    assert!(PortKind::parse("unknown").is_err());
    assert!(PortKind::from_str("unknown").is_err());
    assert_eq!(PortKind::Dependency.index(), 0);
    assert_eq!(PortKind::Control.index(), 1);
    assert_eq!(PortKind::verus_from_index(0), Some(PortKind::Dependency));
    assert_eq!(PortKind::verus_from_index(1), Some(PortKind::Control));
    assert_eq!(PortKind::verus_from_index(2), None);
    assert_eq!(PortKind::verus_parse_bytes(b"dependency"), Some(PortKind::Dependency));
    assert_eq!(PortKind::verus_parse_bytes(b"control"), Some(PortKind::Control));
    assert_eq!(PortKind::verus_parse_bytes(b"other"), None);
    assert_eq!(*PortKind::Dependency.refined_index().as_inner(), 0);
    assert_eq!(*PortKind::Control.refined_index().as_inner(), 1);
}

#[test]
fn workflow_endpoints_rejects_identical_places() {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    assert_eq!(
        WorkflowEndpoints::try_new(p1, p2).map(|ep| (*ep.entry(), *ep.exit(), ep.into_parts())),
        Ok((p1, p2, (p1, p2)))
    );
    assert_eq!(
        WorkflowEndpoints::try_new(p1, p1),
        Err(super::WorkflowEndpointsError::SameEntryAndExit)
    );
    assert!(WorkflowEndpoints::try_new_all(p1, p2).is_ok());
    assert!(WorkflowEndpoints::try_new_all(p1, p1).is_err());
    assert!(WorkflowEndpoints::try_new_all_capped(4, p1, p2).is_ok());
    assert!(WorkflowEndpoints::try_new_all_capped(4, p1, p1).is_err());
}

proptest! {
    #[test]
    fn place_id_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=4096).contains(&raw);
        assert_eq!(PlaceId::try_from_u16(raw).is_some(), expected_ok);
    }

    #[test]
    fn transition_id_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=4096).contains(&raw);
        assert_eq!(TransitionId::try_from_u16(raw).is_some(), expected_ok);
    }

    #[test]
    fn guard_tag_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=1024).contains(&raw);
        assert_eq!(GuardTag::try_from_u16(raw).is_some(), expected_ok);
    }
}

mod exit_output_fanout {
    use super::*;

    mod default {
        use super::*;

        #[test]
        fn returns_unit_fanout_one() {
            assert_eq!(ExitOutputFanout::default(), ExitOutputFanout::ONE);
            assert_eq!(ExitOutputFanout::default().as_u8(), 1);
        }
    }

    mod as_u8 {
        use super::*;

        #[test]
        fn returns_bounded_u8_for_min_mid_and_max() {
            assert_eq!(ExitOutputFanout::ONE.as_u8(), 1);
            assert_eq!(ExitOutputFanout::const_new::<40>().as_u8(), 40);
            assert_eq!(ExitOutputFanout::MAX.as_u8(), 64);
            assert_eq!(ExitOutputFanout::ONE.into_inner().get(), 1);
            assert_eq!(ExitOutputFanout::from_str("40").map(ExitOutputFanout::as_u8), Ok(40));
            assert!(ExitOutputFanout::from_str("0").is_err());
            assert!(ExitOutputFanout::from_str("65").is_err());
            assert!(ExitOutputFanout::from_str("bad").is_err());
        }
    }

    mod as_usize {
        use super::*;

        #[test]
        fn returns_bounded_usize_for_min_mid_and_max() {
            assert_eq!(ExitOutputFanout::ONE.as_usize(), 1);
            assert_eq!(ExitOutputFanout::const_new::<40>().as_usize(), 40);
            assert_eq!(ExitOutputFanout::MAX.as_usize(), 64);
        }
    }

    mod try_from_usize {
        use super::*;

        #[test]
        fn accepts_1_through_64_and_rejects_zero_and_above_max() {
            assert_eq!(ExitOutputFanout::try_from_usize(0), None);
            assert_eq!(ExitOutputFanout::try_from_usize(1), Some(ExitOutputFanout::ONE));
            assert_eq!(
                ExitOutputFanout::try_from_usize(40),
                Some(ExitOutputFanout::const_new::<40>())
            );
            assert_eq!(ExitOutputFanout::try_from_usize(64), Some(ExitOutputFanout::MAX));
            assert_eq!(ExitOutputFanout::try_from_usize(65), None);
            assert_eq!(ExitOutputFanout::try_from_usize(usize::MAX), None);
            let over = NonZeroU8::new(65).map(ExitOutputFanout::try_new);
            assert!(matches!(over, Some(Err(_))));
        }
    }

    mod saturating_from_usize {
        use super::*;

        #[test]
        fn clamps_zero_to_one_and_overflow_to_max() {
            assert_eq!(ExitOutputFanout::saturating_from_usize(0), ExitOutputFanout::ONE);
            assert_eq!(ExitOutputFanout::saturating_from_usize(1), ExitOutputFanout::ONE);
            assert_eq!(
                ExitOutputFanout::saturating_from_usize(40),
                ExitOutputFanout::const_new::<40>()
            );
            assert_eq!(ExitOutputFanout::saturating_from_usize(64), ExitOutputFanout::MAX);
            assert_eq!(ExitOutputFanout::saturating_from_usize(65), ExitOutputFanout::MAX);
            assert_eq!(ExitOutputFanout::saturating_from_usize(255), ExitOutputFanout::MAX);
            assert_eq!(ExitOutputFanout::saturating_from_usize(256), ExitOutputFanout::MAX);
            assert_eq!(ExitOutputFanout::saturating_from_usize(usize::MAX), ExitOutputFanout::MAX);
        }
    }
}

#[cfg(feature = "serde")]
mod port_kind {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::PortKind;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<PortKind>("123").is_err());
            }
        }
    }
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
mod workflow_endpoints {
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use super::super::super::{CompactSerializer, PlaceId, WorkflowEndpoints};

            #[test]
            fn serializes_as_compact_struct_and_propagates_errors() {
                if let Ok(endpoints) =
                    WorkflowEndpoints::try_new(PlaceId::const_new::<1>(), PlaceId::const_new::<2>())
                {
                    assert_eq!(
                        serde::Serialize::serialize(
                            &endpoints,
                            CompactSerializer { fail_at: None }
                        )
                        .ok(),
                        Some(2)
                    );
                    for fail in [0, 1, usize::MAX] {
                        assert!(
                            serde::Serialize::serialize(
                                &endpoints,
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
