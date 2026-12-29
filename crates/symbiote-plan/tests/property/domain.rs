#[cfg(feature = "serde")]
#[path = "../common/compact_serializer.rs"]
mod compact_serializer;

use alloc::borrow::ToOwned;
use alloc::string::ToString;
use core::str::FromStr;

use proptest::prelude::*;

use symbiote_plan::{
    PlanFilter, SafeUnicodeLineError, TaskAssignee, TaskBranch, TaskId, TaskStatus, TaskTitle,
    TaskWorktreePath,
};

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

    #[cfg(feature = "serde")]
    use super::compact_serializer::CompactSerializer;
    use symbiote_plan::{MaxTaskTries, PlanStepKind, TaskAttempt, TaskAttemptError, TaskTryNumber};

    proptest! {
        #[test]
        fn task_attempt_bounds_iteration_and_step_kind_partition_hold(
            try_raw in 0u8..=12,
            max_raw in 0u8..=12,
            kind_idx in 0usize..6,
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
                            let c_ok = serde::Serialize::serialize(&att, CompactSerializer { fail_at: None }).ok();
                            prop_assert_eq!(c_ok, Some(2));
                            for fail in [0, 1, 999, usize::MAX] {
                                let err = serde::Serialize::serialize(
                                    &att,
                                    CompactSerializer { fail_at: Some(fail) },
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
                PlanStepKind::GateTrial,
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

mod test_support {
    use super::*;

    pub(super) fn oracle_safe_unicode_scalar(ch: char) -> bool {
        !ch.is_control()
            && !matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    }

    pub(super) fn check_prop_try_new<T>(
        try_new: fn(alloc::string::String) -> Result<T, SafeUnicodeLineError>,
        as_str: fn(&T) -> &str,
        max: usize,
        raw: &str,
        oversized_extra: usize,
    ) -> Result<(), TestCaseError>
    where
        T: Clone + PartialEq + core::fmt::Debug + AsRef<str> + core::fmt::Display,
    {
        let trimmed = raw.trim_ascii();
        let res = try_new(raw.to_owned());
        if trimmed.is_empty() || trimmed.len() > max {
            prop_assert_eq!(res, Err(SafeUnicodeLineError::ByteLen { actual: trimmed.len(), max }));
        } else if !trimmed.chars().all(oracle_safe_unicode_scalar) {
            prop_assert_eq!(res, Err(SafeUnicodeLineError::UnsafeCharacter));
        } else {
            prop_assert_eq!(res.as_ref().map(as_str), Ok(trimmed));
            if let Ok(val) = res {
                prop_assert_eq!(&val.clone(), &val);
                prop_assert_eq!(val.as_ref(), trimmed);
                prop_assert_eq!(val.to_string(), trimmed);
            }
        }

        let exact = "a".repeat(max);
        let exact_res = try_new(exact.clone());
        prop_assert_eq!(exact_res.as_ref().map(as_str), Ok(exact.as_str()));
        prop_assert_eq!(
            try_new("a".repeat(max + oversized_extra)),
            Err(SafeUnicodeLineError::ByteLen { actual: max + oversized_extra, max })
        );
        prop_assert_eq!(
            try_new("a\u{202e}b".to_owned()),
            Err(SafeUnicodeLineError::UnsafeCharacter)
        );
        let unicode_res = try_new("  Größe prüfen — 日本語  ".to_owned());
        prop_assert_eq!(unicode_res.as_ref().map(as_str), Ok("Größe prüfen — 日本語"));
        Ok(())
    }

    #[cfg(feature = "serde")]
    pub(super) fn check_prop_deserialize<T>(
        try_new: fn(alloc::string::String) -> Result<T, SafeUnicodeLineError>,
        max: usize,
        raw: alloc::string::String,
    ) -> Result<(), TestCaseError>
    where
        T: PartialEq + core::fmt::Debug + for<'de> serde::Deserialize<'de>,
    {
        if let Ok(json) = serde_json::to_string(&raw) {
            let decoded = serde_json::from_str::<T>(&json);
            if raw.len() > max + 64 {
                prop_assert!(decoded.is_err());
            } else {
                prop_assert_eq!(decoded.ok(), try_new(raw).ok());
            }
        }
        let padded_max = alloc::format!(" {} ", "a".repeat(max));
        if let Ok(json) = serde_json::to_string(&padded_max) {
            prop_assert!(serde_json::from_str::<T>(&json).is_ok());
        }
        let bomb = alloc::format!("{}a", " ".repeat(max + 65));
        if let Ok(json) = serde_json::to_string(&bomb) {
            prop_assert!(serde_json::from_str::<T>(&json).is_err());
        }
        prop_assert!(serde_json::from_str::<T>("123").is_err());
        Ok(())
    }
}

#[cfg(feature = "serde")]
use test_support::check_prop_deserialize;
use test_support::check_prop_try_new;

mod safe_unicode_line_error {
    use super::*;

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            proptest! {
                #[test]
                fn formats_both_error_variants(actual in 0usize..=2048, max in 1usize..=1024) {
                    let len_err = SafeUnicodeLineError::ByteLen { actual, max }.to_string();
                    prop_assert_eq!(len_err, alloc::format!("value byte length {actual} is outside 1..={max}"));
                    let char_err = SafeUnicodeLineError::UnsafeCharacter.to_string();
                    prop_assert!(char_err.contains("U+0085") && char_err.contains("U+2028") && char_err.contains("U+2066..=U+2069"));
                }
            }
        }
    }
}

mod safe_unicode_line_text {
    use super::*;

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn clones_equal_to_source(s in "[a-zA-Z0-9 öß日😀]{1,24}") {
                if let Ok(val) = TaskTitle::try_new(s) {
                    let cloned = val.clone();
                    prop_assert_eq!(&cloned, &val);
                    prop_assert_eq!(cloned.as_str(), val.as_str());
                }
            }
        }
    }
}

mod task_title {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn matches_trimmed_byte_bounds_and_safe_unicode_oracle(
                raw in any::<alloc::string::String>(),
                oversized_extra in 1usize..=8,
            ) {
                check_prop_try_new(TaskTitle::try_new, TaskTitle::as_str, 256, &raw, oversized_extra)?;
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_trimmed_text(s in "[a-zA-Z0-9 ößüé日😀]{1,32}") {
                let trimmed = s.trim_ascii();
                if !trimmed.is_empty() {
                    let val = TaskTitle::try_new(s.clone());
                    prop_assert_eq!(val.as_ref().map(TaskTitle::as_str), Ok(trimmed));
                }
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn matches_as_str(s in "[a-zA-Z0-9 öß日]{1,24}") {
                    if let Ok(val) = TaskTitle::try_new(s) {
                        prop_assert_eq!(val.as_ref(), val.as_str());
                    }
                }
            }
        }
    }

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            proptest! {
                #[test]
                fn formats_equal_to_as_str(s in "[a-zA-Z0-9 öß日]{1,24}") {
                    if let Ok(val) = TaskTitle::try_new(s) {
                        prop_assert_eq!(val.to_string(), val.as_str());
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_try_new(raw in any::<alloc::string::String>()) {
                prop_assert_eq!(TaskTitle::from_str(&raw), TaskTitle::try_new(raw));
            }
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_json_string(s in "[a-zA-Z0-9 öß日😀]{1,24}") {
                let trimmed = s.trim_ascii().to_owned();
                if let Ok(val) = TaskTitle::try_new(s) {
                    prop_assert_eq!(serde_json::to_string(&val).ok(), serde_json::to_string(&trimmed).ok());
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        use super::*;

        proptest! {
            #[test]
            fn validates_capped_json_strings(raw in any::<alloc::string::String>()) {
                check_prop_deserialize(TaskTitle::try_new, 256, raw)?;
            }
        }
    }
}

mod task_branch {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn matches_trimmed_byte_bounds_and_safe_unicode_oracle(
                raw in any::<alloc::string::String>(),
                oversized_extra in 1usize..=8,
            ) {
                check_prop_try_new(TaskBranch::try_new, TaskBranch::as_str, 256, &raw, oversized_extra)?;
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_trimmed_text(s in "[a-zA-Z0-9 ößüé日😀]{1,32}") {
                let trimmed = s.trim_ascii();
                if !trimmed.is_empty() {
                    let val = TaskBranch::try_new(s.clone());
                    prop_assert_eq!(val.as_ref().map(TaskBranch::as_str), Ok(trimmed));
                }
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn matches_as_str(s in "[a-zA-Z0-9 öß日]{1,24}") {
                    if let Ok(val) = TaskBranch::try_new(s) {
                        prop_assert_eq!(val.as_ref(), val.as_str());
                    }
                }
            }
        }
    }

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            proptest! {
                #[test]
                fn formats_equal_to_as_str(s in "[a-zA-Z0-9 öß日]{1,24}") {
                    if let Ok(val) = TaskBranch::try_new(s) {
                        prop_assert_eq!(val.to_string(), val.as_str());
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_try_new(raw in any::<alloc::string::String>()) {
                prop_assert_eq!(TaskBranch::from_str(&raw), TaskBranch::try_new(raw));
            }
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_json_string(s in "[a-zA-Z0-9 öß日😀]{1,24}") {
                let trimmed = s.trim_ascii().to_owned();
                if let Ok(val) = TaskBranch::try_new(s) {
                    prop_assert_eq!(serde_json::to_string(&val).ok(), serde_json::to_string(&trimmed).ok());
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        use super::*;

        proptest! {
            #[test]
            fn validates_capped_json_strings(raw in any::<alloc::string::String>()) {
                check_prop_deserialize(TaskBranch::try_new, 256, raw)?;
            }
        }
    }
}

mod task_worktree_path {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn matches_trimmed_byte_bounds_and_safe_unicode_oracle(
                raw in any::<alloc::string::String>(),
                oversized_extra in 1usize..=8,
            ) {
                check_prop_try_new(
                    TaskWorktreePath::try_new,
                    TaskWorktreePath::as_str,
                    1024,
                    &raw,
                    oversized_extra,
                )?;
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_trimmed_text(s in "[a-zA-Z0-9 ößüé日😀]{1,32}") {
                let trimmed = s.trim_ascii();
                if !trimmed.is_empty() {
                    let val = TaskWorktreePath::try_new(s.clone());
                    prop_assert_eq!(val.as_ref().map(TaskWorktreePath::as_str), Ok(trimmed));
                }
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn matches_as_str(s in "[a-zA-Z0-9 öß日]{1,24}") {
                    if let Ok(val) = TaskWorktreePath::try_new(s) {
                        prop_assert_eq!(val.as_ref(), val.as_str());
                    }
                }
            }
        }
    }

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            proptest! {
                #[test]
                fn formats_equal_to_as_str(s in "[a-zA-Z0-9 öß日]{1,24}") {
                    if let Ok(val) = TaskWorktreePath::try_new(s) {
                        prop_assert_eq!(val.to_string(), val.as_str());
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_try_new(raw in any::<alloc::string::String>()) {
                prop_assert_eq!(TaskWorktreePath::from_str(&raw), TaskWorktreePath::try_new(raw));
            }
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_json_string(s in "[a-zA-Z0-9 öß日😀]{1,24}") {
                let trimmed = s.trim_ascii().to_owned();
                if let Ok(val) = TaskWorktreePath::try_new(s) {
                    prop_assert_eq!(serde_json::to_string(&val).ok(), serde_json::to_string(&trimmed).ok());
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        use super::*;

        proptest! {
            #[test]
            fn validates_capped_json_strings(raw in any::<alloc::string::String>()) {
                check_prop_deserialize(TaskWorktreePath::try_new, 1024, raw)?;
            }
        }
    }
}

mod task_assignee {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn matches_trimmed_byte_bounds_and_safe_unicode_oracle(
                raw in any::<alloc::string::String>(),
                oversized_extra in 1usize..=8,
            ) {
                check_prop_try_new(
                    TaskAssignee::try_new,
                    TaskAssignee::as_str,
                    256,
                    &raw,
                    oversized_extra,
                )?;
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_trimmed_text(s in "[a-zA-Z0-9 ößüé日😀]{1,32}") {
                let trimmed = s.trim_ascii();
                if !trimmed.is_empty() {
                    let val = TaskAssignee::try_new(s.clone());
                    prop_assert_eq!(val.as_ref().map(TaskAssignee::as_str), Ok(trimmed));
                }
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn matches_as_str(s in "[a-zA-Z0-9 öß日]{1,24}") {
                    if let Ok(val) = TaskAssignee::try_new(s) {
                        prop_assert_eq!(val.as_ref(), val.as_str());
                    }
                }
            }
        }
    }

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            proptest! {
                #[test]
                fn formats_equal_to_as_str(s in "[a-zA-Z0-9 öß日]{1,24}") {
                    if let Ok(val) = TaskAssignee::try_new(s) {
                        prop_assert_eq!(val.to_string(), val.as_str());
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_try_new(raw in any::<alloc::string::String>()) {
                prop_assert_eq!(TaskAssignee::from_str(&raw), TaskAssignee::try_new(raw));
            }
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_json_string(s in "[a-zA-Z0-9 öß日😀]{1,24}") {
                let trimmed = s.trim_ascii().to_owned();
                if let Ok(val) = TaskAssignee::try_new(s) {
                    prop_assert_eq!(serde_json::to_string(&val).ok(), serde_json::to_string(&trimmed).ok());
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        use super::*;

        proptest! {
            #[test]
            fn validates_capped_json_strings(raw in any::<alloc::string::String>()) {
                check_prop_deserialize(TaskAssignee::try_new, 256, raw)?;
            }
        }
    }
}
