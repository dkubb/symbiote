use core::num::NonZeroU8;

use proptest::prelude::*;

use symbiote_petri::{ExitOutputFanout, GuardTag, PlaceId, TransitionId};

proptest! {
    #[test]
    fn place_id_matches_range(raw in prop_oneof![Just(0u16), any::<u16>()]) {
        let expected = PlaceId::try_from_u16(raw);
        prop_assert_eq!(expected.is_some(), (1..=4096).contains(&raw));
        let raw_str = alloc::format!("{raw}");
        prop_assert_eq!(raw_str.parse::<PlaceId>().ok(), expected);
        let non_numeric = alloc::format!("x{raw}");
        prop_assert!(non_numeric.parse::<PlaceId>().is_err());
    }

    #[test]
    fn transition_id_matches_range(raw in prop_oneof![Just(0u16), any::<u16>()]) {
        let expected = TransitionId::try_from_u16(raw);
        prop_assert_eq!(expected.is_some(), (1..=4096).contains(&raw));
        let raw_str = alloc::format!("{raw}");
        prop_assert_eq!(raw_str.parse::<TransitionId>().ok(), expected);
        let non_numeric = alloc::format!("x{raw}");
        prop_assert!(non_numeric.parse::<TransitionId>().is_err());
    }

    #[test]
    fn guard_tag_matches_range(raw in prop_oneof![Just(0u16), any::<u16>()]) {
        let expected = GuardTag::try_from_u16(raw);
        prop_assert_eq!(expected.is_some(), (1..=1024).contains(&raw));
        if let Some(tag) = expected {
            prop_assert_eq!(tag.as_u16(), raw);
        }
        let raw_str = alloc::format!("{raw}");
        prop_assert_eq!(raw_str.parse::<GuardTag>().ok(), expected);
        let non_numeric = alloc::format!("x{raw}");
        prop_assert!(non_numeric.parse::<GuardTag>().is_err());
    }
}

mod exit_output_fanout {
    use super::*;

    mod default {
        use super::*;

        proptest! {
            #[test]
            fn default_is_always_minimum_unit_fanout(raw in 1u8..=64u8) {
                if let Some(nz) = NonZeroU8::new(raw)
                    && let Ok(val) = ExitOutputFanout::try_new(nz)
                {
                    prop_assert!(ExitOutputFanout::default() <= val);
                    prop_assert_eq!(ExitOutputFanout::default(), ExitOutputFanout::ONE);
                }
            }
        }
    }

    mod as_u8 {
        use super::*;

        proptest! {
            #[test]
            fn matches_raw_nonzero_u8_within_1_to_64(raw in 1u8..=255u8) {
                if let Some(nz) = NonZeroU8::new(raw) {
                    let parsed = ExitOutputFanout::try_new(nz);
                    prop_assert_eq!(parsed.is_ok(), raw <= 64);
                    let raw_str = alloc::format!("{raw}");
                    prop_assert_eq!(raw_str.parse::<ExitOutputFanout>().ok(), parsed.ok());
                    let non_numeric = alloc::format!("x{raw}");
                    prop_assert!(non_numeric.parse::<ExitOutputFanout>().is_err());
                    if let Ok(fanout) = parsed {
                        prop_assert_eq!(fanout.as_u8(), raw);
                    }
                }
            }
        }
    }

    mod as_usize {
        use super::*;

        proptest! {
            #[test]
            fn matches_widened_u8_value(raw in 1u8..=64u8) {
                if let Some(nz) = NonZeroU8::new(raw)
                    && let Ok(fanout) = ExitOutputFanout::try_new(nz)
                {
                    prop_assert_eq!(fanout.as_usize(), usize::from(raw));
                }
            }
        }
    }

    mod try_from_usize {
        use super::*;

        proptest! {
            #[test]
            fn accepts_if_and_only_if_within_1_to_64(raw in 0usize..=512usize) {
                let parsed = ExitOutputFanout::try_from_usize(raw);
                prop_assert_eq!(parsed.is_some(), (1..=64).contains(&raw));
                if let Some(fanout) = parsed {
                    prop_assert_eq!(fanout.as_usize(), raw);
                }
            }
        }
    }

    mod saturating_from_usize {
        use super::*;

        proptest! {
            #[test]
            fn clamps_every_usize_into_1_to_64(raw in prop_oneof![0usize..=512usize, any::<usize>()]) {
                let fanout = ExitOutputFanout::saturating_from_usize(raw);
                let expected = raw.clamp(1, 64);
                prop_assert_eq!(fanout.as_usize(), expected);
            }
        }
    }
}

#[cfg(feature = "serde")]
mod workflow_endpoints_serde {
    use alloc::string::String;
    use core::fmt;

    use serde::ser::{
        self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
        SerializeTuple, SerializeTupleStruct, SerializeTupleVariant, Serializer,
    };

    use super::*;
    use symbiote_petri::WorkflowEndpoints;

    #[derive(Debug, PartialEq, Eq)]
    struct SerErr(String);

    impl fmt::Display for SerErr {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl core::error::Error for SerErr {}
    impl ser::Error for SerErr {
        fn custom<T: fmt::Display>(msg: T) -> Self {
            Self(alloc::format!("{msg}"))
        }
    }

    struct ProbeSer {
        human_readable: bool,
        fail_at: Option<usize>,
        step: usize,
        emitted: usize,
    }
    impl ProbeSer {
        fn bump(&mut self) -> Result<(), SerErr> {
            let cur = self.step;
            self.step += 1;
            if self.fail_at == Some(cur) {
                return Err(SerErr(String::from("fail")));
            }
            Ok(())
        }
    }

    struct ProbeCompound<'a>(&'a mut ProbeSer);
    impl SerializeSeq for ProbeCompound<'_> {
        type Ok = ();
        type Error = SerErr;
        fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerErr> {
            self.0.bump()?;
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), SerErr> {
            Ok(())
        }
    }
    impl SerializeTuple for ProbeCompound<'_> {
        type Ok = ();
        type Error = SerErr;
        fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerErr> {
            self.0.bump()?;
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), SerErr> {
            Ok(())
        }
    }
    impl SerializeTupleStruct for ProbeCompound<'_> {
        type Ok = ();
        type Error = SerErr;
        fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerErr> {
            self.0.bump()?;
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), SerErr> {
            Ok(())
        }
    }
    impl SerializeTupleVariant for ProbeCompound<'_> {
        type Ok = ();
        type Error = SerErr;
        fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerErr> {
            self.0.bump()?;
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), SerErr> {
            Ok(())
        }
    }
    impl SerializeMap for ProbeCompound<'_> {
        type Ok = ();
        type Error = SerErr;
        fn serialize_key<T: ?Sized + Serialize>(&mut self, k: &T) -> Result<(), SerErr> {
            self.0.bump()?;
            k.serialize(&mut *self.0)
        }
        fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), SerErr> {
            self.0.bump()?;
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), SerErr> {
            Ok(())
        }
    }
    impl SerializeStruct for ProbeCompound<'_> {
        type Ok = ();
        type Error = SerErr;
        fn serialize_field<T: ?Sized + Serialize>(
            &mut self,
            _k: &'static str,
            v: &T,
        ) -> Result<(), SerErr> {
            self.0.bump()?;
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), SerErr> {
            Ok(())
        }
    }
    impl SerializeStructVariant for ProbeCompound<'_> {
        type Ok = ();
        type Error = SerErr;
        fn serialize_field<T: ?Sized + Serialize>(
            &mut self,
            _k: &'static str,
            v: &T,
        ) -> Result<(), SerErr> {
            self.0.bump()?;
            v.serialize(&mut *self.0)
        }
        fn end(self) -> Result<(), SerErr> {
            Ok(())
        }
    }
    impl<'a> Serializer for &'a mut ProbeSer {
        type Ok = ();
        type Error = SerErr;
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
        fn serialize_bool(self, _: bool) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_i8(self, _: i8) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_i16(self, _: i16) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_i32(self, _: i32) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_i64(self, _: i64) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_u8(self, _: u8) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_u16(self, _: u16) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_u32(self, _: u32) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_u64(self, _: u64) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_f32(self, _: f32) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_f64(self, _: f64) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_char(self, _: char) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_str(self, _: &str) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_bytes(self, _: &[u8]) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_none(self) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<(), SerErr> {
            v.serialize(self)
        }
        fn serialize_unit(self) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_unit_struct(self, _: &'static str) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_unit_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
        ) -> Result<(), SerErr> {
            self.emitted += 1;
            Ok(())
        }
        fn serialize_newtype_struct<T: ?Sized + Serialize>(
            self,
            _: &'static str,
            v: &T,
        ) -> Result<(), SerErr> {
            v.serialize(self)
        }
        fn serialize_newtype_variant<T: ?Sized + Serialize>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            v: &T,
        ) -> Result<(), SerErr> {
            self.bump()?;
            v.serialize(self)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, SerErr> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, SerErr> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_tuple_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleStruct, SerErr> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleVariant, SerErr> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, SerErr> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStruct, SerErr> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStructVariant, SerErr> {
            self.bump()?;
            Ok(ProbeCompound(self))
        }
    }

    fn run_probe<T: Serialize>(v: &T, hr: bool, fail_at: Option<usize>) -> Result<usize, SerErr> {
        let mut ser = ProbeSer { human_readable: hr, fail_at, step: 0, emitted: 0 };
        v.serialize(&mut ser)?;
        Ok(ser.emitted)
    }

    proptest! {
        #[test]
        fn workflow_endpoints_serializes_compact_and_human_readable_with_error_propagation(
            a in 1u16..=4096,
            b in 1u16..=4096,
        ) {
            if let (Some(pa), Some(pb)) = (PlaceId::try_from_u16(a), PlaceId::try_from_u16(b)) {
                let endpoints = WorkflowEndpoints::try_new(pa, pb);
                prop_assert_eq!(endpoints.is_ok(), pa != pb);
                if let Ok(ep) = endpoints {
                    prop_assert_eq!(run_probe(&ep, false, None), Ok(2));
                    prop_assert_eq!(run_probe(&ep, true, None), Ok(4));
                    for step in 0..=2 {
                        prop_assert!(run_probe(&ep, false, Some(step)).is_err());
                    }
                    for step in 0..=4 {
                        prop_assert!(run_probe(&ep, true, Some(step)).is_err());
                    }
                    if let Ok(wire) = serde_json::to_string(&ep) {
                        prop_assert_eq!(
                            serde_json::from_str::<WorkflowEndpoints>(&wire).ok(),
                            Some(ep)
                        );
                    }
                }
            }
        }
    }
}
