use proptest::prelude::*;
use verin::ClosedSet;

use symbiote_scheduler::{
    AdmissionCount, AvailableCapacity, BlockedCounts, Capacity, CreatedJobCount, CreatedQueueState,
    DispositionKind, ReadyWorkState, TieBreakKey, UnmatchedTokenState,
};

mod admission_count {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_bound(
            raw in prop_oneof![
                0usize..=100_000,
                2_147_483_600usize..=2_147_483_700,
            ]
        ) {
            let expected = raw <= 2_147_483_647;
            let res = AdmissionCount::try_from_usize(raw);
            prop_assert_eq!(res.is_some(), expected);
            if let Some(val) = res {
                prop_assert_eq!(val.as_usize(), raw);
                #[cfg(feature = "serde")]
                {
                    let json = serde_json::to_string(&val);
                    prop_assert!(json.is_ok());
                    if let Ok(encoded) = json {
                        prop_assert_eq!(serde_json::from_str::<AdmissionCount>(&encoded).ok(), Some(val));
                    }
                }
            }
            if let Ok(raw_u32) = u32::try_from(raw) {
                prop_assert_eq!(AdmissionCount::try_new(raw_u32).is_ok(), expected);
                prop_assert_eq!(raw_u32.to_string().parse::<AdmissionCount>().is_ok(), expected);
                let non_numeric = format!("x{raw_u32}");
                prop_assert!(non_numeric.parse::<AdmissionCount>().is_err());
                #[cfg(feature = "serde")]
                {
                    let decoded = serde_json::from_str::<AdmissionCount>(&raw_u32.to_string());
                    prop_assert_eq!(decoded.is_ok(), expected);
                }
            }
        }
    }
}

mod created_job_count {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_bound(
            raw in prop_oneof![
                0usize..=100_000,
                2_147_483_600usize..=2_147_483_700,
            ]
        ) {
            let expected = raw <= 2_147_483_647;
            let res = CreatedJobCount::try_from_usize(raw);
            prop_assert_eq!(res.is_some(), expected);
            if let Some(val) = res {
                prop_assert_eq!(val.as_usize(), raw);
                #[cfg(feature = "serde")]
                {
                    if let Ok(encoded) = serde_json::to_string(&val) {
                        prop_assert_eq!(serde_json::from_str::<CreatedJobCount>(&encoded).ok(), Some(val));
                    }
                }
            }
            if let Ok(raw_u32) = u32::try_from(raw) {
                prop_assert_eq!(CreatedJobCount::try_new(raw_u32).is_ok(), expected);
                prop_assert_eq!(raw_u32.to_string().parse::<CreatedJobCount>().is_ok(), expected);
                let non_numeric = format!("x{raw_u32}");
                prop_assert!(non_numeric.parse::<CreatedJobCount>().is_err());
                #[cfg(feature = "serde")]
                {
                    let decoded = serde_json::from_str::<CreatedJobCount>(&raw_u32.to_string());
                    prop_assert_eq!(decoded.is_ok(), expected);
                }
            }
        }
    }
}

mod available_capacity {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_bound(raw in 0usize..=2048) {
            let expected = raw <= 1024;
            let res = AvailableCapacity::try_from_usize(raw);
            prop_assert_eq!(res.is_some(), expected);
            if let Some(val) = res {
                prop_assert_eq!(val.as_usize(), raw);
                #[cfg(feature = "serde")]
                {
                    if let Ok(encoded) = serde_json::to_string(&val) {
                        prop_assert_eq!(serde_json::from_str::<AvailableCapacity>(&encoded).ok(), Some(val));
                    }
                }
            }
            if let Ok(raw_u16) = u16::try_from(raw) {
                prop_assert_eq!(AvailableCapacity::try_new(raw_u16).is_ok(), expected);
                prop_assert_eq!(raw_u16.to_string().parse::<AvailableCapacity>().is_ok(), expected);
                let non_numeric = format!("x{raw_u16}");
                prop_assert!(non_numeric.parse::<AvailableCapacity>().is_err());
                #[cfg(feature = "serde")]
                {
                    let decoded = serde_json::from_str::<AvailableCapacity>(&raw_u16.to_string());
                    prop_assert_eq!(decoded.is_ok(), expected);
                }
            }
        }
    }
}

mod blocked_counts {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_non_empty_cross_field_invariant(
            admitted_raw in 0u32..=16,
            queued_raw in 0u32..=16,
        ) {
            if let (Ok(admitted), Ok(queued)) = (
                AdmissionCount::try_new(admitted_raw),
                CreatedJobCount::try_new(queued_raw),
            ) {
                let expected = admitted_raw > 0 || queued_raw > 0;
                let built = BlockedCounts::try_new(admitted, queued);
                prop_assert_eq!(built.is_ok(), expected);
                if let Ok(counts) = built {
                    prop_assert_eq!(*counts.admitted(), admitted);
                    prop_assert_eq!(*counts.queued(), queued);
                    #[cfg(feature = "serde")]
                    {
                        if let Ok(encoded) = serde_json::to_string(&counts) {
                            prop_assert_eq!(serde_json::from_str::<BlockedCounts>(&encoded).ok(), Some(counts));
                        }
                    }
                }
                #[cfg(feature = "serde")]
                {
                    let payload = format!(r#"{{"admitted":{admitted_raw},"queued":{queued_raw}}}"#);
                    prop_assert_eq!(serde_json::from_str::<BlockedCounts>(&payload).is_ok(), expected);
                }
            }
        }
    }
}

mod queue_and_work_states {
    use super::*;

    proptest! {
        #[test]
        fn closed_sets_round_trip(idx in 0usize..2) {
            let c = CreatedQueueState::members()[idx];
            prop_assert_eq!(CreatedQueueState::parse(c.as_str()), Ok(c));
            let u = UnmatchedTokenState::members()[idx];
            prop_assert_eq!(UnmatchedTokenState::parse(u.as_str()), Ok(u));
            let r = ReadyWorkState::members()[idx];
            prop_assert_eq!(ReadyWorkState::parse(r.as_str()), Ok(r));
        }
    }
}

mod tie_break_key {
    use super::*;

    proptest! {
        #[test]
        fn accepts_bounded_fields_and_preserves_accessors(
            rank_key in 0u64..=1000,
            causal_depth in 0u32..=65_535,
            job_id in 1u64..=1000,
        ) {
            let built = TieBreakKey::try_new(rank_key, causal_depth, job_id);
            prop_assert_eq!(
                built.map(|k| (*k.rank_key(), *k.causal_depth(), *k.job_id())),
                Ok((rank_key, causal_depth, job_id))
            );
            #[cfg(feature = "serde")]
            {
                if let Ok(key) = built
                    && let Ok(encoded) = serde_json::to_string(&key)
                {
                    prop_assert_eq!(serde_json::from_str::<TieBreakKey>(&encoded).ok(), Some(key));
                }
                let zero_job = format!(r#"{{"rank_key":{rank_key},"causal_depth":{causal_depth},"job_id":0}}"#);
                prop_assert!(serde_json::from_str::<TieBreakKey>(&zero_job).is_err());
            }
        }
    }
}

mod capacity {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_bound(raw in prop_oneof![
            Just(0usize),
            1024usize..=1025,
            Just(65_537usize),
            0usize..=4096,
        ]) {
            let expected = (1..=1024).contains(&raw);
            let result = Capacity::try_from_usize(raw);
            prop_assert_eq!(result.is_some(), expected);
            if let Some(cap) = result {
                prop_assert_eq!(cap.as_usize(), raw);
                #[cfg(feature = "serde")]
                {
                    if let Ok(encoded) = serde_json::to_string(&cap) {
                        prop_assert_eq!(serde_json::from_str::<Capacity>(&encoded).ok(), Some(cap));
                    }
                }
            }
            if let Ok(raw_u16) = u16::try_from(raw) {
                prop_assert_eq!(Capacity::try_from_u16(raw_u16).is_some(), expected);
                prop_assert_eq!(raw_u16.to_string().parse::<Capacity>().is_ok(), expected);
                let non_numeric = format!("x{raw_u16}");
                prop_assert!(non_numeric.parse::<Capacity>().is_err());
                #[cfg(feature = "serde")]
                {
                    let decoded = serde_json::from_str::<Capacity>(&raw_u16.to_string());
                    prop_assert_eq!(decoded.is_ok(), expected);
                }
            }
        }
    }

    mod as_usize {
        use super::*;

        proptest! {
            #[test]
            fn equals_validated_raw_value(raw in 1usize..=1024) {
                let cap = Capacity::try_from_usize(raw);
                prop_assert_eq!(cap.map(Capacity::as_usize), Some(raw));
            }
        }
    }
}

mod disposition_kind {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..4) {
            let kind = DispositionKind::members()[idx];
            prop_assert_eq!(kind.index(), idx);
            prop_assert_eq!(DispositionKind::verus_from_index(idx), Some(kind));
            prop_assert_eq!(DispositionKind::parse(kind.as_str()), Ok(kind));
            prop_assert_eq!(DispositionKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
        }
    }
}

#[cfg(feature = "serde")]
mod compact_model_serde {
    use core::fmt;

    use serde::ser::{
        self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
        SerializeTuple, SerializeTupleStruct, SerializeTupleVariant, Serializer,
    };

    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct CompactSerError(String);

    impl fmt::Display for CompactSerError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl core::error::Error for CompactSerError {}

    impl ser::Error for CompactSerError {
        fn custom<T: fmt::Display>(msg: T) -> Self {
            Self(msg.to_string())
        }
    }

    struct ProbeSerializer {
        human_readable: bool,
        fail_at: Option<usize>,
        step: usize,
        emitted: usize,
    }

    impl ProbeSerializer {
        fn new(human_readable: bool, fail_at: Option<usize>) -> Self {
            Self { human_readable, fail_at, step: 0, emitted: 0 }
        }

        fn bump(&mut self) -> Result<(), CompactSerError> {
            let cur = self.step;
            self.step += 1;
            if self.fail_at == Some(cur) {
                return Err(CompactSerError("injected failure".to_owned()));
            }
            Ok(())
        }
    }

    struct ProbeCompound<'a>(&'a mut ProbeSerializer);

    impl SerializeSeq for ProbeCompound<'_> {
        type Ok = ();
        type Error = CompactSerError;
        fn serialize_element<T: ?Sized + Serialize>(
            &mut self,
            value: &T,
        ) -> Result<(), Self::Error> {
            self.0.bump()?;
            value.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl SerializeTuple for ProbeCompound<'_> {
        type Ok = ();
        type Error = CompactSerError;
        fn serialize_element<T: ?Sized + Serialize>(
            &mut self,
            value: &T,
        ) -> Result<(), Self::Error> {
            self.0.bump()?;
            value.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl SerializeTupleStruct for ProbeCompound<'_> {
        type Ok = ();
        type Error = CompactSerError;
        fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
            self.0.bump()?;
            value.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl SerializeTupleVariant for ProbeCompound<'_> {
        type Ok = ();
        type Error = CompactSerError;
        fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
            self.0.bump()?;
            value.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl SerializeMap for ProbeCompound<'_> {
        type Ok = ();
        type Error = CompactSerError;
        fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<(), Self::Error> {
            self.0.bump()?;
            key.serialize(&mut *self.0)
        }
        fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Self::Error> {
            self.0.bump()?;
            value.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl SerializeStruct for ProbeCompound<'_> {
        type Ok = ();
        type Error = CompactSerError;
        fn serialize_field<T: ?Sized + Serialize>(
            &mut self,
            _key: &'static str,
            value: &T,
        ) -> Result<(), Self::Error> {
            self.0.bump()?;
            value.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl SerializeStructVariant for ProbeCompound<'_> {
        type Ok = ();
        type Error = CompactSerError;
        fn serialize_field<T: ?Sized + Serialize>(
            &mut self,
            _key: &'static str,
            value: &T,
        ) -> Result<(), Self::Error> {
            self.0.bump()?;
            value.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl<'a> Serializer for &'a mut ProbeSerializer {
        type Ok = ();
        type Error = CompactSerError;
        type SerializeSeq = ProbeCompound<'a>;
        type SerializeTuple = ProbeCompound<'a>;
        type SerializeTupleStruct = ProbeCompound<'a>;
        type SerializeTupleVariant = ProbeCompound<'a>;
        type SerializeMap = ProbeCompound<'a>;
        type SerializeStruct = ProbeCompound<'a>;
        type SerializeStructVariant = ProbeCompound<'a>;

        fn is_human_readable(&self) -> bool {
            self.human_readable
        }
        fn serialize_bool(self, _v: bool) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_i8(self, _v: i8) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_i16(self, _v: i16) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_i32(self, _v: i32) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_i64(self, _v: i64) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_u8(self, _v: u8) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_u16(self, _v: u16) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_u32(self, _v: u32) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_u64(self, _v: u64) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_f32(self, _v: f32) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_f64(self, _v: f64) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_char(self, _v: char) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_str(self, _v: &str) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_bytes(self, _v: &[u8]) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_none(self) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<(), Self::Error> {
            value.serialize(self)
        }
        fn serialize_unit(self) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_unit_struct(self, _name: &'static str) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_unit_variant(
            self,
            _name: &'static str,
            _variant_index: u32,
            _variant: &'static str,
        ) -> Result<(), Self::Error> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_newtype_struct<T: ?Sized + Serialize>(
            self,
            _name: &'static str,
            value: &T,
        ) -> Result<(), Self::Error> {
            value.serialize(self)
        }
        fn serialize_newtype_variant<T: ?Sized + Serialize>(
            self,
            _name: &'static str,
            _variant_index: u32,
            _variant: &'static str,
            value: &T,
        ) -> Result<(), Self::Error> {
            self.bump()?;
            value.serialize(self)
        }
        fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_tuple_struct(
            self,
            _name: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeTupleStruct, Self::Error> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_tuple_variant(
            self,
            _name: &'static str,
            _variant_index: u32,
            _variant: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeTupleVariant, Self::Error> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_struct(
            self,
            _name: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeStruct, Self::Error> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_struct_variant(
            self,
            _name: &'static str,
            _variant_index: u32,
            _variant: &'static str,
            _len: usize,
        ) -> Result<Self::SerializeStructVariant, Self::Error> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
    }

    fn probe_serialize<T: Serialize>(
        value: &T,
        human_readable: bool,
        fail_at: Option<usize>,
    ) -> Result<usize, CompactSerError> {
        let mut ser = ProbeSerializer::new(human_readable, fail_at);
        value.serialize(&mut ser)?;
        Ok(ser.emitted)
    }

    proptest! {
        #[test]
        fn blocked_counts_and_tie_break_key_serialize_compact_and_human_readable_with_error_propagation(
            admitted in 1usize..=64,
            queued in 0usize..=64,
            rank_key in 0u64..=1000,
            causal_depth in 0u32..=65_535,
            job_id in 1u64..=1000,
        ) {
            if let Some(counts) = AdmissionCount::try_from_usize(admitted)
                .zip(CreatedJobCount::try_from_usize(queued))
                .and_then(|(a, q)| BlockedCounts::try_new(a, q).ok())
            {
                prop_assert_eq!(probe_serialize(&counts, false, None), Ok(2));
                prop_assert_eq!(probe_serialize(&counts, true, None), Ok(4));
                for step in 0..=2 {
                    prop_assert!(probe_serialize(&counts, false, Some(step)).is_err());
                }
                for step in 0..=4 {
                    prop_assert!(probe_serialize(&counts, true, Some(step)).is_err());
                }
            }
            if let Ok(key) = TieBreakKey::try_new(rank_key, causal_depth, job_id) {
                prop_assert_eq!(probe_serialize(&key, false, None), Ok(3));
                prop_assert_eq!(probe_serialize(&key, true, None), Ok(6));
                for step in 0..=3 {
                    prop_assert!(probe_serialize(&key, false, Some(step)).is_err());
                }
                for step in 0..=6 {
                    prop_assert!(probe_serialize(&key, true, Some(step)).is_err());
                }
            }
        }
    }
}
