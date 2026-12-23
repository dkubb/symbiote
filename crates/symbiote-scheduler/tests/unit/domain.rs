use core::str::FromStr;

use verin::ClosedSet;

use super::{
    AdmissionCount, AvailableCapacity, BlockedCounts, BlockedCountsError, Capacity,
    CreatedJobCount, CreatedQueueState, DispositionKind, ReadyWorkState, TieBreakKey,
    UnmatchedTokenState,
};

mod admission_count {
    use super::*;

    #[test]
    fn enforces_bounds_0_to_2_147_483_647() {
        let zero = AdmissionCount::const_new::<0>();
        let above_legacy = AdmissionCount::const_new::<100_000>();
        let max = AdmissionCount::const_new::<2_147_483_647>();
        assert_eq!(zero.as_usize(), 0);
        assert_eq!(above_legacy.as_usize(), 100_000);
        assert_eq!(max.as_usize(), 2_147_483_647);
        assert_eq!(AdmissionCount::try_new(4).map(AdmissionCount::as_usize), Ok(4));
        assert_eq!(AdmissionCount::from_str("4").map(AdmissionCount::as_usize), Ok(4));
        assert!(AdmissionCount::from_str("invalid").is_err());
        assert!(AdmissionCount::try_new(2_147_483_648).is_err());
        #[cfg(feature = "serde")]
        {
            assert_eq!(
                serde_json::from_str::<AdmissionCount>("4").ok(),
                AdmissionCount::try_new(4).ok()
            );
            assert!(serde_json::from_str::<AdmissionCount>("\"4\"").is_err());
        }
    }
}

mod created_job_count {
    use super::*;

    #[test]
    fn enforces_bounds_0_to_2_147_483_647() {
        let zero = CreatedJobCount::const_new::<0>();
        let above_legacy = CreatedJobCount::const_new::<100_000>();
        let max = CreatedJobCount::const_new::<2_147_483_647>();
        assert_eq!(zero.as_usize(), 0);
        assert_eq!(above_legacy.as_usize(), 100_000);
        assert_eq!(max.as_usize(), 2_147_483_647);
        assert_eq!(CreatedJobCount::try_new(7).map(CreatedJobCount::as_usize), Ok(7));
        assert_eq!(CreatedJobCount::from_str("7").map(CreatedJobCount::as_usize), Ok(7));
        assert!(CreatedJobCount::from_str("invalid").is_err());
        assert!(CreatedJobCount::try_new(2_147_483_648).is_err());
        #[cfg(feature = "serde")]
        {
            assert_eq!(
                serde_json::from_str::<CreatedJobCount>("7").ok(),
                CreatedJobCount::try_new(7).ok()
            );
            assert!(serde_json::from_str::<CreatedJobCount>("\"7\"").is_err());
        }
    }
}

mod available_capacity_remaining {
    use super::super::{AdmissionCount, AvailableCapacity, Capacity};

    #[test]
    fn is_exact_at_every_boundary_and_never_wraps() {
        let cases = [
            (1, 0, 1),
            (1, 1, 0),
            (4, 5, 0),
            (1024, 0, 1024),
            (1024, 1023, 1),
            (8, 2_147_483_647, 0),
        ];
        for (capacity, admitted, expected) in cases {
            let checked = Capacity::try_from_usize(capacity)
                .zip(AdmissionCount::try_from_usize(admitted))
                .map(|(cap, adm)| AvailableCapacity::remaining(cap, adm).as_usize());
            assert_eq!(checked, Some(expected));
        }
    }
}

mod available_capacity {
    use super::*;

    #[test]
    fn enforces_bounds_0_to_1024() {
        let zero = AvailableCapacity::const_new::<0>();
        let max = AvailableCapacity::const_new::<1024>();
        assert_eq!(zero.as_usize(), 0);
        assert_eq!(max.as_usize(), 1024);
        assert_eq!(AvailableCapacity::try_new(16).map(AvailableCapacity::as_usize), Ok(16));
        assert_eq!(AvailableCapacity::from_str("16").map(AvailableCapacity::as_usize), Ok(16));
        assert!(AvailableCapacity::from_str("invalid").is_err());
        assert!(AvailableCapacity::try_new(1025).is_err());
        #[cfg(feature = "serde")]
        {
            assert_eq!(
                serde_json::from_str::<AvailableCapacity>("16").ok(),
                AvailableCapacity::try_new(16).ok()
            );
            assert!(serde_json::from_str::<AvailableCapacity>("\"16\"").is_err());
        }
    }
}

mod blocked_counts {
    use super::*;

    #[test]
    fn accepts_non_empty_counts_and_rejects_zero_zero() {
        let c1 = BlockedCounts::try_new(
            AdmissionCount::const_new::<1>(),
            CreatedJobCount::const_new::<0>(),
        );
        let c2 = BlockedCounts::try_new(
            AdmissionCount::const_new::<0>(),
            CreatedJobCount::const_new::<2>(),
        );
        let c3 = BlockedCounts::try_new(
            AdmissionCount::const_new::<3>(),
            CreatedJobCount::const_new::<4>(),
        );
        assert_eq!(c1.map(|c| (c.admitted().as_usize(), c.queued().as_usize())), Ok((1, 0)));
        assert_eq!(c2.map(|c| (c.admitted().as_usize(), c.queued().as_usize())), Ok((0, 2)));
        assert_eq!(
            c3.map(BlockedCounts::into_parts),
            Ok((AdmissionCount::const_new::<3>(), CreatedJobCount::const_new::<4>()))
        );
        assert_eq!(
            BlockedCounts::try_new(
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<0>()
            ),
            Err(BlockedCountsError::NoBlockedWork)
        );
        assert!(
            BlockedCounts::try_new_all(
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<0>()
            )
            .is_ok()
        );
        assert!(
            BlockedCounts::try_new_all(
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<0>()
            )
            .is_err()
        );
        assert!(
            BlockedCounts::try_new_all_capped(
                4,
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<1>()
            )
            .is_ok()
        );
        assert!(
            BlockedCounts::try_new_all_capped(
                4,
                AdmissionCount::const_new::<0>(),
                CreatedJobCount::const_new::<0>()
            )
            .is_err()
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_zero_zero_wire_value() {
        let counts = BlockedCounts::try_new(
            AdmissionCount::const_new::<2>(),
            CreatedJobCount::const_new::<3>(),
        );
        assert!(counts.is_ok());
        if let Ok(counts) = counts {
            let encoded = serde_json::to_string(&counts);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<BlockedCounts>(&json).ok(), Some(counts));
            }
        }
        assert!(serde_json::from_str::<BlockedCounts>(r#"{"admitted":0,"queued":0}"#).is_err());
        assert!(
            serde_json::from_str::<BlockedCounts>(r#"{"admitted":2147483648,"queued":0}"#).is_err()
        );
    }

    #[cfg(feature = "serde")]
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use super::super::super::{
                AdmissionCount, BlockedCounts, CompactSerializer, CreatedJobCount,
            };

            #[test]
            fn serializes_as_compact_struct_and_propagates_errors() {
                if let Ok(counts) = BlockedCounts::try_new(
                    AdmissionCount::const_new::<1>(),
                    CreatedJobCount::const_new::<2>(),
                ) {
                    assert_eq!(
                        serde::Serialize::serialize(&counts, CompactSerializer { fail_at: None })
                            .ok(),
                        Some(2)
                    );
                    for fail in [0, 1, usize::MAX] {
                        assert!(
                            serde::Serialize::serialize(
                                &counts,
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

mod queue_and_work_states {
    use super::*;

    #[test]
    fn round_trips_closed_set_wire_values() {
        assert_eq!(
            CreatedQueueState::members(),
            &[CreatedQueueState::Empty, CreatedQueueState::NonEmpty]
        );
        for (idx, &state) in CreatedQueueState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(CreatedQueueState::parse(state.as_str()), Ok(state));
            assert_eq!(CreatedQueueState::from_str(state.as_str()), Ok(state));
            assert_eq!(state.to_string(), state.as_str());
        }
        assert!(CreatedQueueState::parse("bad").is_err());

        assert_eq!(
            UnmatchedTokenState::members(),
            &[UnmatchedTokenState::None, UnmatchedTokenState::Present]
        );
        for (idx, &state) in UnmatchedTokenState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(UnmatchedTokenState::parse(state.as_str()), Ok(state));
            assert_eq!(UnmatchedTokenState::from_str(state.as_str()), Ok(state));
            assert_eq!(state.to_string(), state.as_str());
        }
        assert!(UnmatchedTokenState::parse("bad").is_err());

        assert_eq!(ReadyWorkState::members(), &[ReadyWorkState::None, ReadyWorkState::Available]);
        for (idx, &state) in ReadyWorkState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(ReadyWorkState::parse(state.as_str()), Ok(state));
            assert_eq!(ReadyWorkState::from_str(state.as_str()), Ok(state));
            assert_eq!(state.to_string(), state.as_str());
        }
        assert!(ReadyWorkState::parse("bad").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_wire_values() {
        for &state in CreatedQueueState::members() {
            let encoded = serde_json::to_string(&state);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<CreatedQueueState>(&json).ok(), Some(state));
            }
        }
        assert!(serde_json::from_str::<CreatedQueueState>("\"bad\"").is_err());
        assert!(serde_json::from_str::<CreatedQueueState>("123").is_err());

        for &state in UnmatchedTokenState::members() {
            let encoded = serde_json::to_string(&state);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<UnmatchedTokenState>(&json).ok(), Some(state));
            }
        }
        assert!(serde_json::from_str::<UnmatchedTokenState>("\"bad\"").is_err());
        assert!(serde_json::from_str::<UnmatchedTokenState>("123").is_err());

        for &state in ReadyWorkState::members() {
            let encoded = serde_json::to_string(&state);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<ReadyWorkState>(&json).ok(), Some(state));
            }
        }
        assert!(serde_json::from_str::<ReadyWorkState>("\"bad\"").is_err());
        assert!(serde_json::from_str::<ReadyWorkState>("123").is_err());
    }
}

mod tie_break_key {
    use super::*;

    #[test]
    fn validates_field_bounds_and_exposes_named_accessors() {
        let valid = TieBreakKey::try_new(3, 5, 9);
        assert_eq!(valid.map(|k| (*k.rank_key(), *k.causal_depth(), *k.job_id())), Ok((3, 5, 9)));
        assert!(TieBreakKey::try_new(0, 0, 0).is_err());
        assert!(TieBreakKey::try_new(0, 65_536, 1).is_err());
        assert!(TieBreakKey::try_new(u64::MAX, 0, 1).is_err());
        assert!(TieBreakKey::try_new(0, 0, u64::MAX).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_wire_values() {
        let key = TieBreakKey::try_new(3, 5, 9);
        assert!(key.is_ok());
        if let Ok(key) = key {
            let encoded = serde_json::to_string(&key);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<TieBreakKey>(&json).ok(), Some(key));
            }
        }
        assert!(
            serde_json::from_str::<TieBreakKey>(r#"{"rank_key":0,"causal_depth":0,"job_id":0}"#)
                .is_err()
        );
    }

    #[cfg(feature = "serde")]
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use super::super::super::{CompactSerializer, TieBreakKey};

            #[test]
            fn serializes_as_compact_struct_and_propagates_errors() {
                if let Ok(key) = TieBreakKey::try_new(1, 2, 3) {
                    assert_eq!(
                        serde::Serialize::serialize(&key, CompactSerializer { fail_at: None }).ok(),
                        Some(3)
                    );
                    for fail in [0, 1, 2, usize::MAX] {
                        assert!(
                            serde::Serialize::serialize(
                                &key,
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

mod capacity {
    use super::*;

    #[test]
    fn accepts_valid_bounds_and_rejects_out_of_range() {
        let min = Capacity::const_new::<1>();
        let max = Capacity::const_new::<1024>();
        assert_eq!(min.as_inner().get(), 1);
        assert_eq!(min.as_u16(), 1);
        assert_eq!(max.into_inner().get(), 1024);
        assert_eq!(max.as_u16(), 1024);
        assert_eq!(core::num::NonZeroU16::new(1).map(Capacity::try_new), Some(Ok(min)));
        assert_eq!(core::num::NonZeroU16::new(1024).map(Capacity::try_new), Some(Ok(max)));
        assert_eq!(core::num::NonZeroU16::new(1).map(Capacity::try_from), Some(Ok(min)));
        assert_eq!(Capacity::try_from_u16(1), Some(min));
        assert_eq!(Capacity::try_from_u16(1024), Some(max));
        assert_eq!(Capacity::try_from_u16(0), None);
        assert_eq!(Capacity::try_from_u16(1025), None);
        assert_eq!(Capacity::try_from_usize(1), Some(min));
        assert_eq!(Capacity::try_from_usize(1024), Some(max));
        assert_eq!(Capacity::try_from_usize(0), None);
        assert_eq!(Capacity::try_from_usize(1025), None);
        assert_eq!(Capacity::from_str("64").ok(), Capacity::try_from_u16(64));
        assert_eq!(min.to_string(), "1");
        assert!(core::num::NonZeroU16::new(1025).is_some_and(|nz| Capacity::try_new(nz).is_err()));
        assert!(Capacity::from_str("0").is_err());
        assert!(Capacity::from_str("1025").is_err());
        assert!(Capacity::from_str("invalid").is_err());
        assert!(min < max);
        assert_eq!(AdmissionCount::try_from_usize(0).map(AdmissionCount::as_u32), Some(0));
        assert_eq!(AdmissionCount::try_from_usize(2_147_483_648), None);
        assert_eq!(CreatedJobCount::try_from_usize(0).map(CreatedJobCount::as_u32), Some(0));
        assert_eq!(CreatedJobCount::try_from_usize(2_147_483_648), None);
        assert_eq!(AvailableCapacity::try_from_usize(0).map(AvailableCapacity::as_u16), Some(0));
        assert_eq!(AvailableCapacity::try_from_usize(1025), None);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_out_of_range() {
        let cap = Capacity::const_new::<8>();
        assert_eq!(serde_json::to_string(&cap).ok().as_deref(), Some("8"));
        assert_eq!(serde_json::from_str::<Capacity>("8").ok(), Some(cap));
        assert!(serde_json::from_str::<Capacity>("0").is_err());
        assert!(serde_json::from_str::<Capacity>("1025").is_err());
        assert!(serde_json::from_str::<Capacity>("\"8\"").is_err());
    }

    mod as_usize {
        use super::*;

        #[test]
        fn returns_underlying_capacity_bound() {
            assert_eq!(Capacity::const_new::<1>().as_usize(), 1);
            assert_eq!(Capacity::const_new::<32>().as_usize(), 32);
            assert_eq!(Capacity::const_new::<1024>().as_usize(), 1024);
        }
    }
}

mod disposition_kind {
    use super::*;

    #[test]
    fn enforces_four_state_closed_set_and_priority_order() {
        assert_eq!(
            DispositionKind::members(),
            &[
                DispositionKind::Selected,
                DispositionKind::Blocked,
                DispositionKind::Stuck,
                DispositionKind::Waiting,
            ]
        );
        for (idx, &kind) in DispositionKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(DispositionKind::verus_from_index(idx), Some(kind));
            assert_eq!(DispositionKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(DispositionKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(DispositionKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(DispositionKind::verus_from_index(4), None);
        assert_eq!(DispositionKind::verus_parse_bytes(b"unknown"), None);
        assert!(DispositionKind::parse("unknown").is_err());
        assert!(DispositionKind::from_str("unknown").is_err());
        assert!(DispositionKind::Selected < DispositionKind::Blocked);
        assert!(DispositionKind::Blocked < DispositionKind::Stuck);
        assert!(DispositionKind::Stuck < DispositionKind::Waiting);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &kind in DispositionKind::members() {
            let encoded = serde_json::to_string(&kind);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<DispositionKind>(&json).ok(), Some(kind));
            }
        }
        assert!(serde_json::from_str::<DispositionKind>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<DispositionKind>("123").is_err());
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
