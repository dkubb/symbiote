use alloc::borrow::ToOwned;

use proptest::prelude::*;

use super::{PlanFilter, TaskId, TaskStatus};

mod task_id {
    use super::*;

    fn is_allowed(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/')
    }

    proptest! {
        #[test]
        fn try_new_matches_trimmed_alphabet_and_bounds(raw in "[a-zA-Z0-9_./: \\t-]{0,140}") {
            let trimmed = raw.trim_ascii().to_owned();
            let expected = !trimmed.is_empty()
                && trimmed.len() <= 128
                && trimmed.bytes().all(is_allowed);
            let parsed = TaskId::try_new(raw);
            prop_assert_eq!(parsed.is_ok(), expected);
            if let Ok(id) = parsed {
                prop_assert_eq!(id.as_str(), trimmed.as_str());
                prop_assert_eq!(id.first_byte(), trimmed.as_bytes()[0]);
            }
        }
    }
}

mod plan_filter {
    use super::*;

    proptest! {
        #[test]
        fn admission_is_monotonic_across_filters(idx in 0usize..4) {
            let status = [
                TaskStatus::Pending,
                TaskStatus::Active,
                TaskStatus::Completed,
                TaskStatus::Error,
            ][idx];
            if PlanFilter::PendingOnly.allows_status(status) {
                prop_assert!(PlanFilter::Runnable.allows_status(status));
            }
            if PlanFilter::Runnable.allows_status(status) {
                prop_assert!(PlanFilter::All.allows_status(status));
            }
            let ext_all = PlanFilter::All.external_prerequisite_satisfied(status);
            let ext_run = PlanFilter::Runnable.external_prerequisite_satisfied(status);
            let ext_pend = PlanFilter::PendingOnly.external_prerequisite_satisfied(status);
            prop_assert!(ext_all);
            prop_assert_eq!(ext_run, status.is_completed());
            prop_assert_eq!(ext_pend, status.is_completed());
            prop_assert_eq!(
                usize::from(status.is_pending())
                    + usize::from(status.is_active())
                    + usize::from(status.is_completed())
                    + usize::from(status.is_error()),
                1
            );
        }
    }
}

mod attempts_and_step_kinds {
    use core::str::FromStr;

    use proptest::prelude::*;

    use crate::domain::{MaxTaskTries, PlanStepKind, TaskAttempt, TaskAttemptError, TaskTryNumber};

    #[cfg(feature = "serde")]
    struct CompactSer {
        fail_at: Option<usize>,
    }

    #[cfg(feature = "serde")]
    #[derive(Debug)]
    struct CompactSerErr;

    #[cfg(feature = "serde")]
    impl core::fmt::Display for CompactSerErr {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("compact ser error")
        }
    }

    #[cfg(feature = "serde")]
    impl core::error::Error for CompactSerErr {}

    #[cfg(feature = "serde")]
    impl serde::ser::Error for CompactSerErr {
        fn custom<T: core::fmt::Display>(_msg: T) -> Self {
            Self
        }
    }

    #[cfg(feature = "serde")]
    struct CompactSeq {
        fail_at: Option<usize>,
        count: usize,
    }

    #[cfg(feature = "serde")]
    impl serde::ser::SerializeSeq for CompactSeq {
        type Ok = usize;
        type Error = CompactSerErr;
        fn serialize_element<T: ?Sized + serde::Serialize>(
            &mut self,
            _v: &T,
        ) -> Result<(), Self::Error> {
            let idx = self.count;
            self.count += 1;
            if self.fail_at == Some(idx) { Err(CompactSerErr) } else { Ok(()) }
        }
        fn end(self) -> Result<Self::Ok, Self::Error> {
            if self.fail_at == Some(usize::MAX) { Err(CompactSerErr) } else { Ok(self.count) }
        }
    }

    #[cfg(feature = "serde")]
    impl serde::ser::SerializeTuple for CompactSeq {
        type Ok = usize;
        type Error = CompactSerErr;
        fn serialize_element<T: ?Sized + serde::Serialize>(
            &mut self,
            v: &T,
        ) -> Result<(), Self::Error> {
            serde::ser::SerializeSeq::serialize_element(self, v)
        }
        fn end(self) -> Result<Self::Ok, Self::Error> {
            serde::ser::SerializeSeq::end(self)
        }
    }

    #[cfg(feature = "serde")]
    impl serde::ser::SerializeTupleStruct for CompactSeq {
        type Ok = usize;
        type Error = CompactSerErr;
        fn serialize_field<T: ?Sized + serde::Serialize>(
            &mut self,
            v: &T,
        ) -> Result<(), Self::Error> {
            serde::ser::SerializeSeq::serialize_element(self, v)
        }
        fn end(self) -> Result<Self::Ok, Self::Error> {
            serde::ser::SerializeSeq::end(self)
        }
    }

    #[cfg(feature = "serde")]
    impl serde::ser::SerializeStruct for CompactSeq {
        type Ok = usize;
        type Error = CompactSerErr;
        fn serialize_field<T: ?Sized + serde::Serialize>(
            &mut self,
            _k: &'static str,
            v: &T,
        ) -> Result<(), Self::Error> {
            serde::ser::SerializeSeq::serialize_element(self, v)
        }
        fn end(self) -> Result<Self::Ok, Self::Error> {
            serde::ser::SerializeSeq::end(self)
        }
    }

    #[cfg(feature = "serde")]
    impl serde::ser::Serializer for CompactSer {
        type Ok = usize;
        type Error = CompactSerErr;
        type SerializeSeq = CompactSeq;
        type SerializeTuple = CompactSeq;
        type SerializeTupleStruct = CompactSeq;
        type SerializeTupleVariant = serde::ser::Impossible<usize, CompactSerErr>;
        type SerializeMap = serde::ser::Impossible<usize, CompactSerErr>;
        type SerializeStruct = CompactSeq;
        type SerializeStructVariant = serde::ser::Impossible<usize, CompactSerErr>;
        fn is_human_readable(&self) -> bool {
            false
        }
        fn serialize_bool(self, _: bool) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_i8(self, _: i8) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_i16(self, _: i16) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_i32(self, _: i32) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_i64(self, _: i64) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_u8(self, _: u8) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_u16(self, _: u16) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_u32(self, _: u32) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_u64(self, _: u64) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_f32(self, _: f32) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_f64(self, _: f64) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_char(self, _: char) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_str(self, _: &str) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_bytes(self, _: &[u8]) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_none(self) -> Result<usize, CompactSerErr> {
            Ok(0)
        }
        fn serialize_some<T: ?Sized + serde::Serialize>(
            self,
            v: &T,
        ) -> Result<usize, CompactSerErr> {
            v.serialize(self)
        }
        fn serialize_unit(self) -> Result<usize, CompactSerErr> {
            Ok(0)
        }
        fn serialize_unit_struct(self, _: &'static str) -> Result<usize, CompactSerErr> {
            Ok(0)
        }
        fn serialize_unit_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
        ) -> Result<usize, CompactSerErr> {
            Ok(0)
        }
        fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
            self,
            _: &'static str,
            v: &T,
        ) -> Result<usize, CompactSerErr> {
            v.serialize(self)
        }
        fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: &T,
        ) -> Result<usize, CompactSerErr> {
            Err(CompactSerErr)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, CompactSerErr> {
            Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
        }
        fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, CompactSerErr> {
            Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
        }
        fn serialize_tuple_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleStruct, CompactSerErr> {
            Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleVariant, CompactSerErr> {
            Err(CompactSerErr)
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, CompactSerErr> {
            Err(CompactSerErr)
        }
        fn serialize_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStruct, CompactSerErr> {
            if self.fail_at == Some(999) {
                Err(CompactSerErr)
            } else {
                Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
            }
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStructVariant, CompactSerErr> {
            Err(CompactSerErr)
        }
    }

    proptest! {
        #[test]
        fn task_attempt_bounds_iteration_and_step_kind_partition_hold(
            try_raw in 0u8..=12,
            max_raw in 0u8..=12,
            kind_idx in 0usize..5,
        ) {
            let max_opt = MaxTaskTries::try_from_u8(max_raw);
            let try_opt = TaskTryNumber::try_from_u8(try_raw);
            prop_assert_eq!(max_opt.is_some(), (1..=8).contains(&max_raw));
            prop_assert_eq!(try_opt.is_some(), (1..=8).contains(&try_raw));
            let s_max = alloc::format!("{max_raw}");
            let s_try = alloc::format!("{try_raw}");
            prop_assert_eq!(MaxTaskTries::from_str(&s_max).ok(), max_opt);
            prop_assert_eq!(TaskTryNumber::from_str(&s_try).ok(), try_opt);
            prop_assert!(MaxTaskTries::from_str("bad").is_err());
            prop_assert!(TaskTryNumber::from_str("bad").is_err());

            if let (Some(tn), Some(mt)) = (try_opt, max_opt) {
                prop_assert_eq!(tn.as_usize(), usize::from(try_raw));
                prop_assert_eq!(mt.as_usize(), usize::from(max_raw));
                let res = TaskAttempt::try_new(tn, mt);
                if try_raw <= max_raw {
                    prop_assert!(res.is_ok());
                    if let Ok(att) = res {
                        prop_assert_eq!(att.is_first_try(), try_raw == 1);
                        prop_assert_eq!(att.is_final_try(), try_raw == max_raw);
                        let next = att.next_try();
                        prop_assert_eq!(next.is_some(), try_raw < max_raw);
                        if let Some(n) = next {
                            prop_assert_eq!(n.try_number().as_u8(), try_raw + 1);
                            prop_assert_eq!(*n.max_tries(), mt);
                        }
                        #[cfg(feature = "serde")]
                        {
                            let encoded = serde_json::to_string(&att);
                            prop_assert!(encoded.is_ok());
                            if let Ok(json) = encoded {
                                let decoded = serde_json::from_str::<TaskAttempt>(&json).ok();
                                prop_assert_eq!(decoded, Some(att));
                            }
                            let c_ok = serde::Serialize::serialize(&att, CompactSer { fail_at: None }).ok();
                            prop_assert_eq!(c_ok, Some(2));
                            for fail in [0, 1, 999, usize::MAX] {
                                let err = serde::Serialize::serialize(
                                    &att,
                                    CompactSer { fail_at: Some(fail) },
                                );
                                prop_assert!(err.is_err());
                            }
                            let bad_json = alloc::format!("{{\"try_number\":9,\"max_tries\":{max_raw}}}");
                            prop_assert!(serde_json::from_str::<TaskAttempt>(&bad_json).is_err());
                            let bad_try = serde_json::from_str::<TaskTryNumber>("0");
                            let bad_max = serde_json::from_str::<MaxTaskTries>("9");
                            prop_assert!(bad_try.is_err() && bad_max.is_err());
                        }
                    }
                } else {
                    prop_assert_eq!(res, Err(TaskAttemptError::TryExceedsMax));
                    #[cfg(feature = "serde")]
                    {
                        let invalid_json = alloc::format!(
                            "{{\"try_number\":{try_raw},\"max_tries\":{max_raw}}}"
                        );
                        prop_assert!(serde_json::from_str::<TaskAttempt>(&invalid_json).is_err());
                    }
                }
            }

            let kind = [
                PlanStepKind::PlanFork,
                PlanStepKind::Task,
                PlanStepKind::Gate,
                PlanStepKind::GatePass,
                PlanStepKind::PlanJoin,
            ][kind_idx];
            prop_assert_eq!(
                usize::from(kind.is_synthetic())
                    + usize::from(kind.is_task())
                    + usize::from(kind.is_gate()),
                1
            );
        }
    }
}
