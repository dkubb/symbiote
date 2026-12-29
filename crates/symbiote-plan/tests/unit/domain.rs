use alloc::borrow::ToOwned;
use alloc::string::{String, ToString};
use alloc::vec;
use core::str::FromStr;

use verin::ClosedSet;

use symbiote_plan::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, CompileMode, DEFAULT_MAX_TASK_TRIES, FIRST_GATE_CAPABILITY_ID,
    FIRST_GATE_PASS_CAPABILITY_ID, FIRST_TASK_CAPABILITY_ID, GATE_FAIL_GUARD, GATE_PASS_GUARD,
    LAST_GATE_CAPABILITY_ID, LAST_GATE_PASS_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID,
    MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, MAX_TASK_TRIES, MaxTaskTries,
    PlanFilter, PlanStepKind, PlanTask, PlanYaml, SafeUnicodeLineError, TaskAssignee, TaskAttempt,
    TaskAttemptError, TaskBranch, TaskDescription, TaskId, TaskStatus, TaskTitle, TaskTryNumber,
    TaskWorktreePath, WORK_DONE_GUARD,
};

mod constants {
    use super::*;

    #[test]
    fn capability_constants_are_disjoint_and_bounded() {
        assert_eq!(CAP_PLAN_FORK.as_u16(), 1);
        assert_eq!(CAP_PLAN_JOIN.as_u16(), 2);
        assert_eq!(FIRST_TASK_CAPABILITY_ID, 1001);
        assert_eq!(LAST_TASK_CAPABILITY_ID, 2024);
        assert_eq!(FIRST_GATE_CAPABILITY_ID, 2025);
        assert_eq!(LAST_GATE_CAPABILITY_ID, 3048);
        assert_eq!(FIRST_GATE_PASS_CAPABILITY_ID, 3049);
        assert_eq!(LAST_GATE_PASS_CAPABILITY_ID, 4072);
        assert_eq!(MAX_PLAN_YAML_BYTES, 1_048_576);
        assert_eq!(MAX_PLAN_TASKS, 1024);
        assert_eq!(MAX_DEPENDS_PER_TASK, 64);
        assert_eq!(MAX_TASK_TRIES, 8);
        assert_eq!(DEFAULT_MAX_TASK_TRIES, 3);
        assert_eq!(WORK_DONE_GUARD.as_u16(), 1);
        assert_eq!(GATE_PASS_GUARD.as_u16(), 1);
        assert_eq!(GATE_FAIL_GUARD.as_u16(), 2);
        assert_eq!(CompileMode::default(), CompileMode::Direct);
    }
}

mod gate_loop_domains {
    use super::*;

    #[test]
    fn validates_max_task_tries_try_number_and_task_attempt() {
        assert_eq!(MaxTaskTries::ONE.as_u8(), 1);
        assert_eq!(MaxTaskTries::ONE.as_usize(), 1);
        assert_eq!(MaxTaskTries::DEFAULT.as_u8(), DEFAULT_MAX_TASK_TRIES);
        assert_eq!(MaxTaskTries::try_from_u8(0), None);
        assert_eq!(MaxTaskTries::try_from_u8(9), None);
        assert_eq!(MaxTaskTries::try_from_u8(8).map(MaxTaskTries::as_u8), Some(8));

        assert_eq!(TaskTryNumber::FIRST.as_u8(), 1);
        assert_eq!(TaskTryNumber::FIRST.as_usize(), 1);
        assert_eq!(TaskTryNumber::try_from_u8(0), None);
        assert_eq!(TaskTryNumber::try_from_u8(9), None);
        assert_eq!(TaskTryNumber::try_from_u8(3).map(TaskTryNumber::as_u8), Some(3));

        let max3 = MaxTaskTries::DEFAULT;
        let t1 = TaskTryNumber::FIRST;
        let t2 = TaskTryNumber::try_from_u8(2);
        let t3 = TaskTryNumber::try_from_u8(3);
        let t4 = TaskTryNumber::try_from_u8(4);

        assert!(t2.is_some() && t3.is_some() && t4.is_some());
        if let (Some(t2), Some(t3), Some(t4)) = (t2, t3, t4) {
            let a1 = TaskAttempt::try_new(t1, max3);
            assert!(a1.is_ok());
            if let Ok(a1) = a1 {
                assert!(a1.is_first_try());
                assert!(!a1.is_final_try());
                let a2 = a1.next_try();
                assert_eq!(a2.map(|a| *a.try_number()), Some(t2));
                if let Some(a2) = a2 {
                    assert!(!a2.is_first_try());
                    assert!(!a2.is_final_try());
                    let a3 = a2.next_try();
                    assert_eq!(a3.map(|a| *a.try_number()), Some(t3));
                    if let Some(a3) = a3 {
                        assert!(a3.is_final_try());
                        assert_eq!(a3.next_try(), None);
                    }
                }
            }
            assert_eq!(TaskAttempt::try_new(t4, max3), Err(TaskAttemptError::TryExceedsMax));
        }

        #[cfg(feature = "serde")]
        {
            assert_eq!(serde_json::to_string(&MaxTaskTries::DEFAULT).ok().as_deref(), Some("3"));
            assert_eq!(serde_json::from_str::<MaxTaskTries>("3").ok(), Some(MaxTaskTries::DEFAULT));
            assert!(serde_json::from_str::<MaxTaskTries>("0").is_err());
            assert!(serde_json::from_str::<MaxTaskTries>("9").is_err());
            assert!(serde_json::from_str::<TaskTryNumber>("0").is_err());
            if let Ok(att) = TaskAttempt::try_new(TaskTryNumber::FIRST, MaxTaskTries::DEFAULT) {
                let wire = serde_json::to_string(&att);
                assert!(wire.is_ok());
                if let Ok(json) = wire {
                    assert_eq!(serde_json::from_str::<TaskAttempt>(&json).ok(), Some(att));
                }
            }
            assert!(
                serde_json::from_str::<TaskAttempt>(r#"{"try_number":4,"max_tries":3}"#).is_err()
            );
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn rejects_sequence_deserialization_of_task_attempt() {
        struct TupleStructDe([u8; 2]);
        impl<'de> serde::Deserializer<'de> for TupleStructDe {
            type Error = serde::de::value::Error;
            fn deserialize_any<V: serde::de::Visitor<'de>>(
                self,
                visitor: V,
            ) -> Result<V::Value, Self::Error> {
                visitor.visit_seq(serde::de::value::SeqDeserializer::new(self.0.into_iter()))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf
                option unit unit_struct newtype_struct seq tuple tuple_struct map struct
                enum identifier ignored_any
            }
        }
        assert!(<TaskAttempt as serde::Deserialize>::deserialize(TupleStructDe([1, 2])).is_err());
    }
}

mod plan_yaml {
    use super::*;

    #[test]
    fn preserves_indentation_and_enforces_byte_bounds() {
        let raw = "  tasks:\n  - id: T-1\n".to_owned();
        let parsed = PlanYaml::try_new(raw.clone());
        assert_eq!(parsed.as_ref().map(PlanYaml::as_str), Ok(raw.as_str()));
        assert_eq!(PlanYaml::from_str("tasks: []").as_ref().map(PlanYaml::as_str), Ok("tasks: []"));
        assert!(PlanYaml::try_new(String::new()).is_err());
        assert!(PlanYaml::try_new("a".repeat(MAX_PLAN_YAML_BYTES + 1)).is_err());
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_plan::PlanYaml;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<PlanYaml>("123").is_err());
            }
        }
    }
}

mod task_id {
    use super::*;

    #[test]
    fn normalizes_and_validates_bounds_and_alphabet() {
        let trimmed = TaskId::try_new("  T-PLAN_1.0/a  ".to_owned());
        assert_eq!(trimmed.as_ref().map(TaskId::as_str), Ok("T-PLAN_1.0/a"));
        assert_eq!(trimmed.as_ref().map(TaskId::first_byte), Ok(b'T'));
        assert_eq!(TaskId::from_str("T-2").as_ref().map(TaskId::as_str), Ok("T-2"));

        let max_raw = "A".repeat(128);
        assert_eq!(
            TaskId::try_new(max_raw.clone()).as_ref().map(TaskId::as_str),
            Ok(max_raw.as_str())
        );

        assert!(TaskId::try_new(String::new()).is_err());
        assert!(TaskId::try_new("   \t\n ".to_owned()).is_err());
        assert!(TaskId::try_new("A".repeat(129)).is_err());
        assert!(TaskId::try_new("bad space".to_owned()).is_err());
        assert!(TaskId::try_new("bad:colon".to_owned()).is_err());
        assert!(TaskId::try_new("caf\u{00e9}".to_owned()).is_err());
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_plan::TaskId;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<TaskId>("123").is_err());
            }
        }
    }
}

mod string_domains {
    use super::*;

    #[test]
    fn validates_title_description_branch_worktree_and_assignee() {
        assert_eq!(
            TaskTitle::try_new("  Build plan compiler  ".to_owned())
                .as_ref()
                .map(TaskTitle::as_str),
            Ok("Build plan compiler")
        );
        assert!(TaskTitle::try_new(String::new()).is_err());
        assert!(TaskTitle::try_new("line1\nline2".to_owned()).is_err());
        assert!(TaskTitle::try_new("x".repeat(257)).is_err());

        assert_eq!(
            TaskDescription::try_new("  Line 1\nLine 2  ".to_owned())
                .as_ref()
                .map(TaskDescription::as_str),
            Ok("Line 1\nLine 2")
        );
        assert!(TaskDescription::try_new("   ".to_owned()).is_err());
        assert!(TaskDescription::try_new("x".repeat(16_385)).is_err());

        assert_eq!(
            TaskBranch::try_new("  dkubb/add/plan-to-petri ".to_owned())
                .as_ref()
                .map(TaskBranch::as_str),
            Ok("dkubb/add/plan-to-petri")
        );
        assert!(TaskBranch::try_new(String::new()).is_err());
        assert!(TaskBranch::try_new("bad\nbranch".to_owned()).is_err());
        assert!(TaskBranch::try_new("b".repeat(257)).is_err());

        assert_eq!(
            TaskWorktreePath::try_new("  worktrees/plan-to-petri  ".to_owned())
                .as_ref()
                .map(TaskWorktreePath::as_str),
            Ok("worktrees/plan-to-petri")
        );
        assert!(TaskWorktreePath::try_new(String::new()).is_err());
        assert!(TaskWorktreePath::try_new("bad\tpath".to_owned()).is_err());
        assert!(TaskWorktreePath::try_new("p".repeat(1025)).is_err());

        assert_eq!(
            TaskAssignee::try_new("  worker-plan ".to_owned()).as_ref().map(TaskAssignee::as_str),
            Ok("worker-plan")
        );
        assert!(TaskAssignee::try_new(String::new()).is_err());
        assert!(TaskAssignee::try_new("bad\nassignee".to_owned()).is_err());
        assert!(TaskAssignee::try_new("a".repeat(257)).is_err());
    }
}

mod task_status {
    use super::*;

    #[test]
    fn enforces_closed_set_and_partition_predicates() {
        assert_eq!(
            TaskStatus::members(),
            &[TaskStatus::Pending, TaskStatus::Active, TaskStatus::Completed, TaskStatus::Error]
        );
        for (idx, &status) in TaskStatus::members().iter().enumerate() {
            assert_eq!(status.index(), idx);
            assert_eq!(*status.refined_index().as_inner(), idx);
            assert_eq!(TaskStatus::verus_from_index(idx), Some(status));
            assert_eq!(TaskStatus::parse(status.as_str()), Ok(status));
            assert_eq!(TaskStatus::from_str(status.as_str()), Ok(status));
            assert_eq!(TaskStatus::verus_parse_bytes(status.as_str().as_bytes()), Some(status));
            assert_eq!(status.to_string(), status.as_str());

            let true_count = usize::from(status.is_pending())
                + usize::from(status.is_active())
                + usize::from(status.is_completed())
                + usize::from(status.is_error());
            assert_eq!(true_count, 1);
        }
        assert_eq!(TaskStatus::verus_from_index(4), None);
        assert_eq!(TaskStatus::verus_parse_bytes(b"unknown"), None);
        assert!(TaskStatus::parse("unknown").is_err());
        assert!(TaskStatus::from_str("unknown").is_err());
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_plan::TaskStatus;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<TaskStatus>("123").is_err());
            }
        }
    }
}

mod plan_filter {
    use super::*;

    #[test]
    fn enforces_closed_set_and_monotonic_predicates() {
        assert_eq!(
            PlanFilter::members(),
            &[PlanFilter::All, PlanFilter::Runnable, PlanFilter::PendingOnly]
        );
        for (idx, &filter) in PlanFilter::members().iter().enumerate() {
            assert_eq!(filter.index(), idx);
            assert_eq!(*filter.refined_index().as_inner(), idx);
            assert_eq!(PlanFilter::verus_from_index(idx), Some(filter));
            assert_eq!(PlanFilter::parse(filter.as_str()), Ok(filter));
            assert_eq!(PlanFilter::from_str(filter.as_str()), Ok(filter));
            assert_eq!(PlanFilter::verus_parse_bytes(filter.as_str().as_bytes()), Some(filter));
            assert_eq!(filter.to_string(), filter.as_str());
        }
        assert_eq!(PlanFilter::verus_from_index(3), None);
        assert_eq!(PlanFilter::verus_parse_bytes(b"other"), None);
        assert!(PlanFilter::parse("other").is_err());
        assert!(PlanFilter::from_str("other").is_err());

        for &status in TaskStatus::members() {
            assert!(PlanFilter::All.allows_status(status));
            assert!(PlanFilter::All.external_prerequisite_satisfied(status));
            assert_eq!(
                PlanFilter::Runnable.allows_status(status),
                status.is_pending() || status.is_active()
            );
            assert_eq!(
                PlanFilter::Runnable.external_prerequisite_satisfied(status),
                status.is_completed()
            );
            assert_eq!(PlanFilter::PendingOnly.allows_status(status), status.is_pending());
            assert_eq!(
                PlanFilter::PendingOnly.external_prerequisite_satisfied(status),
                status.is_completed()
            );
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_plan::PlanFilter;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<PlanFilter>("123").is_err());
            }
        }
    }
}

mod plan_step_kind {
    use super::*;

    #[test]
    fn enforces_closed_set_and_synthetic_predicates() {
        assert_eq!(
            PlanStepKind::members(),
            &[
                PlanStepKind::PlanFork,
                PlanStepKind::Task,
                PlanStepKind::Gate,
                PlanStepKind::GatePass,
                PlanStepKind::PlanJoin,
                PlanStepKind::GateTrial,
            ]
        );
        for (idx, &kind) in PlanStepKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(PlanStepKind::verus_from_index(idx), Some(kind));
            assert_eq!(PlanStepKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(PlanStepKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(PlanStepKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
            let classes = usize::from(kind.is_synthetic())
                + usize::from(kind.is_task())
                + usize::from(kind.is_gate());
            assert_eq!(classes, 1);
        }
        assert!(PlanStepKind::PlanFork.is_synthetic());
        assert!(PlanStepKind::Task.is_task());
        assert!(PlanStepKind::Gate.is_gate());
        assert!(PlanStepKind::GatePass.is_synthetic());
        assert!(PlanStepKind::PlanJoin.is_synthetic());
        assert_eq!(PlanStepKind::verus_from_index(6), None);
        assert_eq!(PlanStepKind::verus_parse_bytes(b"other"), None);
        assert!(PlanStepKind::parse("other").is_err());
        assert!(PlanStepKind::from_str("other").is_err());
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_plan::PlanStepKind;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<PlanStepKind>("123").is_err());
            }
        }
    }
}

mod plan_task {
    use super::*;

    #[test]
    fn builder_populates_and_exposes_all_fields() {
        let id = TaskId::from_str("T-1");
        let dep = TaskId::from_str("T-0");
        let title = TaskTitle::from_str("Compile plan");
        let desc = TaskDescription::from_str("Translate plan into WorkflowNet.");
        let branch = TaskBranch::from_str("dkubb/add/plan");
        let wt = TaskWorktreePath::from_str("worktrees/plan");
        let assignee = TaskAssignee::from_str("worker-plan");

        let built = id
            .ok()
            .zip(dep.ok())
            .zip(title.ok())
            .zip(desc.ok())
            .zip(branch.ok())
            .zip(wt.ok())
            .zip(assignee.ok())
            .map(|((((((id, dep), title), desc), branch), wt), assignee)| {
                let task = PlanTask::new(id.clone(), title.clone(), TaskStatus::Active)
                    .with_description(desc.clone())
                    .with_depends_on(vec![dep.clone()])
                    .with_git_branch(branch.clone())
                    .with_git_worktree_path(wt.clone())
                    .with_assignee(assignee.clone());

                assert_eq!(task.id(), &id);
                assert_eq!(task.title(), &title);
                assert_eq!(task.description(), Some(&desc));
                assert_eq!(task.status(), TaskStatus::Active);
                assert_eq!(task.depends_on(), &[dep]);
                assert_eq!(task.git_branch(), Some(&branch));
                assert_eq!(task.git_worktree_path(), Some(&wt));
                assert_eq!(task.assignee(), Some(&assignee));

                #[cfg(feature = "serde")]
                {
                    let encoded = serde_json::to_string(&task);
                    assert!(encoded.is_ok());
                    if let Ok(json) = encoded {
                        assert_eq!(serde_json::from_str::<PlanTask>(&json).ok(), Some(task));
                    }
                }
            });
        assert_eq!(built, Some(()));
    }
}

mod safe_unicode_line_error {
    use super::*;

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            #[test]
            fn formats_byte_len_and_unsafe_character_variants() {
                let len_msg = SafeUnicodeLineError::ByteLen { actual: 0, max: 256 }.to_string();
                assert_eq!(len_msg, "value byte length 0 is outside 1..=256");

                let char_msg = SafeUnicodeLineError::UnsafeCharacter.to_string();
                assert!(char_msg.contains("U+0085"));
                assert!(char_msg.contains("U+2028"));
                assert!(char_msg.contains("U+2029"));
                assert!(char_msg.contains("U+202A..=U+202E"));
                assert!(char_msg.contains("U+2066..=U+2069"));
            }
        }
    }
}

mod safe_unicode_line_text {
    use super::*;

    mod clone {
        use super::*;

        #[test]
        fn clones_validated_unicode_line_identically() {
            let title = TaskTitle::try_new("Größe prüfen — 日本語".to_owned());
            let cloned = title.clone();
            assert_eq!(cloned, title);
            assert_eq!(cloned.as_ref().map(TaskTitle::as_str), Ok("Größe prüfen — 日本語"));
        }
    }
}

mod test_support {
    use super::*;

    pub(super) fn assert_try_new_contract<T>(
        try_new: fn(String) -> Result<T, SafeUnicodeLineError>,
        as_str: fn(&T) -> &str,
        max: usize,
        sample: &str,
    ) where
        T: Clone + PartialEq + core::fmt::Debug + AsRef<str> + core::fmt::Display,
    {
        let raw = alloc::format!("  {sample}  ");
        let ok = try_new(raw);
        assert_eq!(ok.as_ref().map(as_str), Ok(sample));
        assert_eq!(ok.clone(), ok);
        assert_eq!(ok.as_ref().map(AsRef::as_ref), Ok(sample));
        assert_eq!(ok.as_ref().map(ToString::to_string).as_deref(), Ok(sample));

        let max_exact = "a".repeat(max);
        assert_eq!(try_new(max_exact.clone()).as_ref().map(as_str), Ok(max_exact.as_str()));
        assert_eq!(try_new(String::new()), Err(SafeUnicodeLineError::ByteLen { actual: 0, max }));
        assert_eq!(
            try_new("   \t\n ".to_owned()),
            Err(SafeUnicodeLineError::ByteLen { actual: 0, max })
        );
        assert_eq!(
            try_new("a".repeat(max + 1)),
            Err(SafeUnicodeLineError::ByteLen { actual: max + 1, max })
        );
        for bad in [
            "a\nb",
            "a\tb",
            "a\x7fb",
            "a\u{0085}b",
            "a\u{061c}b",
            "a\u{200e}b",
            "a\u{200f}b",
            "a\u{2028}b",
            "a\u{2029}b",
            "a\u{202e}b",
            "a\u{2066}b",
            "a\u{2069}b",
        ] {
            assert_eq!(try_new(bad.to_owned()), Err(SafeUnicodeLineError::UnsafeCharacter));
        }
    }

    pub(super) fn assert_from_str_contract<T>(as_str: fn(&T) -> &str, max: usize, sample: &str)
    where
        T: FromStr<Err = SafeUnicodeLineError> + PartialEq + core::fmt::Debug,
    {
        assert_eq!(
            T::from_str(alloc::format!(" {sample} ").as_str()).as_ref().map(as_str),
            Ok(sample)
        );
        assert_eq!(T::from_str(""), Err(SafeUnicodeLineError::ByteLen { actual: 0, max }));
        assert_eq!(T::from_str("a\u{202e}b"), Err(SafeUnicodeLineError::UnsafeCharacter));
    }

    #[cfg(feature = "serde")]
    pub(super) fn assert_deserialize_contract<T>(as_str: fn(&T) -> &str, max: usize, sample: &str)
    where
        T: for<'de> serde::Deserialize<'de>,
    {
        let padded = alloc::format!("  {sample}  ");
        let json = serde_json::to_string(&padded).ok();
        let decoded = json.as_deref().and_then(|j| serde_json::from_str::<T>(j).ok());
        assert_eq!(decoded.as_ref().map(as_str), Some(sample));

        let padded_max = alloc::format!(" {} ", "a".repeat(max));
        let padded_json = serde_json::to_string(&padded_max).ok();
        let decoded_max = padded_json.as_deref().and_then(|j| serde_json::from_str::<T>(j).ok());
        assert_eq!(decoded_max.as_ref().map(|v| as_str(v).len()), Some(max));

        let bomb = alloc::format!("{}a", " ".repeat(max + 65));
        let bomb_json = serde_json::to_string(&bomb).ok();
        assert!(bomb_json.as_deref().is_some_and(|j| serde_json::from_str::<T>(j).is_err()));

        assert!(serde_json::from_str::<T>("123").is_err());
        assert!(serde_json::from_str::<T>("\"\"").is_err());
        assert!(serde_json::from_str::<T>("\"a\\u202eb\"").is_err());
    }
}

#[cfg(feature = "serde")]
use test_support::assert_deserialize_contract;
use test_support::{assert_from_str_contract, assert_try_new_contract};

mod task_title {
    use super::*;

    const SAMPLE: &str = "Größe prüfen — 日本語";

    mod try_new {
        use super::*;

        #[test]
        fn trims_enforces_bounds_and_unicode_single_line_rules() {
            assert_try_new_contract(TaskTitle::try_new, TaskTitle::as_str, 256, SAMPLE);
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn returns_normalized_unicode_slice() {
            let val = TaskTitle::try_new(alloc::format!(" {SAMPLE} "));
            assert_eq!(val.as_ref().map(TaskTitle::as_str), Ok(SAMPLE));
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn borrows_as_str_slice() {
                let val = TaskTitle::try_new(SAMPLE.to_owned());
                assert_eq!(val.as_ref().map(AsRef::as_ref), Ok(SAMPLE));
            }
        }
    }

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            #[test]
            fn formats_validated_value_verbatim() {
                let val = TaskTitle::try_new(SAMPLE.to_owned());
                assert_eq!(val.as_ref().map(ToString::to_string).as_deref(), Ok(SAMPLE));
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn delegates_to_try_new() {
            assert_from_str_contract(TaskTitle::as_str, 256, SAMPLE);
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        #[test]
        fn serializes_as_plain_json_string() {
            let val = TaskTitle::try_new(SAMPLE.to_owned());
            let expected = serde_json::to_string(SAMPLE).ok();
            assert_eq!(val.ok().and_then(|v| serde_json::to_string(&v).ok()), expected);
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        use super::*;

        #[test]
        fn accepts_valid_unicode_with_slack_and_rejects_invalid_or_over_cap() {
            assert_deserialize_contract(TaskTitle::as_str, 256, SAMPLE);
        }
    }
}

#[cfg(feature = "serde")]
mod task_description {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_plan::TaskDescription;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<TaskDescription>("123").is_err());
            }
        }
    }
}

mod task_branch {
    use super::*;

    const SAMPLE: &str = "dkubb/add/größe";

    mod try_new {
        use super::*;

        #[test]
        fn trims_enforces_bounds_and_unicode_single_line_rules() {
            assert_try_new_contract(TaskBranch::try_new, TaskBranch::as_str, 256, SAMPLE);
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn returns_normalized_unicode_slice() {
            let val = TaskBranch::try_new(alloc::format!(" {SAMPLE} "));
            assert_eq!(val.as_ref().map(TaskBranch::as_str), Ok(SAMPLE));
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn borrows_as_str_slice() {
                let val = TaskBranch::try_new(SAMPLE.to_owned());
                assert_eq!(val.as_ref().map(AsRef::as_ref), Ok(SAMPLE));
            }
        }
    }

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            #[test]
            fn formats_validated_value_verbatim() {
                let val = TaskBranch::try_new(SAMPLE.to_owned());
                assert_eq!(val.as_ref().map(ToString::to_string).as_deref(), Ok(SAMPLE));
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn delegates_to_try_new() {
            assert_from_str_contract(TaskBranch::as_str, 256, SAMPLE);
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        #[test]
        fn serializes_as_plain_json_string() {
            let val = TaskBranch::try_new(SAMPLE.to_owned());
            let expected = serde_json::to_string(SAMPLE).ok();
            assert_eq!(val.ok().and_then(|v| serde_json::to_string(&v).ok()), expected);
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        use super::*;

        #[test]
        fn accepts_valid_unicode_with_slack_and_rejects_invalid_or_over_cap() {
            assert_deserialize_contract(TaskBranch::as_str, 256, SAMPLE);
        }
    }
}

mod task_worktree_path {
    use super::*;

    const SAMPLE: &str = "/srv/größe/日本語/repo";

    mod try_new {
        use super::*;

        #[test]
        fn trims_enforces_bounds_and_unicode_single_line_rules() {
            assert_try_new_contract(
                TaskWorktreePath::try_new,
                TaskWorktreePath::as_str,
                1024,
                SAMPLE,
            );
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn returns_normalized_unicode_slice() {
            let val = TaskWorktreePath::try_new(alloc::format!(" {SAMPLE} "));
            assert_eq!(val.as_ref().map(TaskWorktreePath::as_str), Ok(SAMPLE));
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn borrows_as_str_slice() {
                let val = TaskWorktreePath::try_new(SAMPLE.to_owned());
                assert_eq!(val.as_ref().map(AsRef::as_ref), Ok(SAMPLE));
            }
        }
    }

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            #[test]
            fn formats_validated_value_verbatim() {
                let val = TaskWorktreePath::try_new(SAMPLE.to_owned());
                assert_eq!(val.as_ref().map(ToString::to_string).as_deref(), Ok(SAMPLE));
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn delegates_to_try_new() {
            assert_from_str_contract(TaskWorktreePath::as_str, 1024, SAMPLE);
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        #[test]
        fn serializes_as_plain_json_string() {
            let val = TaskWorktreePath::try_new(SAMPLE.to_owned());
            let expected = serde_json::to_string(SAMPLE).ok();
            assert_eq!(val.ok().and_then(|v| serde_json::to_string(&v).ok()), expected);
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        use super::*;

        #[test]
        fn accepts_valid_unicode_with_slack_and_rejects_invalid_or_over_cap() {
            assert_deserialize_contract(TaskWorktreePath::as_str, 1024, SAMPLE);
        }
    }
}

mod task_assignee {
    use super::*;

    const SAMPLE: &str = "José-María / 山田太郎";

    mod try_new {
        use super::*;

        #[test]
        fn trims_enforces_bounds_and_unicode_single_line_rules() {
            assert_try_new_contract(TaskAssignee::try_new, TaskAssignee::as_str, 256, SAMPLE);
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn returns_normalized_unicode_slice() {
            let val = TaskAssignee::try_new(alloc::format!(" {SAMPLE} "));
            assert_eq!(val.as_ref().map(TaskAssignee::as_str), Ok(SAMPLE));
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn borrows_as_str_slice() {
                let val = TaskAssignee::try_new(SAMPLE.to_owned());
                assert_eq!(val.as_ref().map(AsRef::as_ref), Ok(SAMPLE));
            }
        }
    }

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            #[test]
            fn formats_validated_value_verbatim() {
                let val = TaskAssignee::try_new(SAMPLE.to_owned());
                assert_eq!(val.as_ref().map(ToString::to_string).as_deref(), Ok(SAMPLE));
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn delegates_to_try_new() {
            assert_from_str_contract(TaskAssignee::as_str, 256, SAMPLE);
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        #[test]
        fn serializes_as_plain_json_string() {
            let val = TaskAssignee::try_new(SAMPLE.to_owned());
            let expected = serde_json::to_string(SAMPLE).ok();
            assert_eq!(val.ok().and_then(|v| serde_json::to_string(&v).ok()), expected);
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        use super::*;

        #[test]
        fn accepts_valid_unicode_with_slack_and_rejects_invalid_or_over_cap() {
            assert_deserialize_contract(TaskAssignee::as_str, 256, SAMPLE);
        }
    }
}

mod gate_loop_domain {
    use super::*;

    #[test]
    fn parses_orders_and_validates_gate_loop_domain_types() {
        let tries = MaxTaskTries::const_new::<3>();
        let tnum = TaskTryNumber::const_new::<2>();
        let attempt = TaskAttempt::try_new(tnum, tries).expect("valid attempt");
        assert!(tries > MaxTaskTries::ONE);
        assert!(tnum > TaskTryNumber::FIRST);
        let first_of_one =
            TaskAttempt::try_new(TaskTryNumber::FIRST, MaxTaskTries::ONE).expect("1/1");
        assert!(attempt > first_of_one);
        assert_eq!(CompileMode::default(), CompileMode::Direct);
        assert!(CompileMode::GateLoop(tries) > CompileMode::Direct);
        assert_eq!(MaxTaskTries::from_str("3").ok(), Some(tries));
        assert!(MaxTaskTries::from_str("0").is_err());
        assert_eq!(TaskTryNumber::from_str("2").ok(), Some(tnum));
        assert!(TaskTryNumber::from_str("0").is_err());

        #[cfg(feature = "serde")]
        {
            assert_eq!(serde_json::to_string(&tries).ok(), Some("3".to_owned()));
            assert_eq!(serde_json::from_str::<MaxTaskTries>("3").ok(), Some(tries));
            assert!(serde_json::from_str::<MaxTaskTries>("0").is_err());
            assert!(serde_json::from_str::<MaxTaskTries>("9").is_err());
            assert_eq!(serde_json::to_string(&tnum).ok(), Some("2".to_owned()));
            assert_eq!(serde_json::from_str::<TaskTryNumber>("2").ok(), Some(tnum));
            assert!(serde_json::from_str::<TaskTryNumber>("0").is_err());
            assert!(serde_json::from_str::<TaskTryNumber>("9").is_err());
            let encoded = serde_json::to_string(&attempt).expect("serialize");
            assert_eq!(serde_json::from_str::<TaskAttempt>(&encoded).ok(), Some(attempt));
            assert!(serde_json::from_str::<TaskAttempt>("[2, 3]").is_err());
            assert!(serde_json::from_str::<TaskAttempt>("[4, 2]").is_err());
            assert!(
                serde_json::from_str::<TaskAttempt>(r#"{"try_number":4,"max_tries":2}"#).is_err()
            );
            assert!(
                serde_json::from_str::<TaskAttempt>(r#"{"try_number":0,"max_tries":2}"#).is_err()
            );
            assert!(
                serde_json::from_str::<TaskAttempt>(r#"{"try_number":1,"max_tries":9}"#).is_err()
            );
        }
    }
}

#[cfg(feature = "serde")]
#[path = "../common/compact_serializer.rs"]
mod compact_serializer;

#[cfg(feature = "serde")]
mod task_attempt {
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use super::super::super::compact_serializer::CompactSerializer;
            use symbiote_plan::{MaxTaskTries, TaskAttempt, TaskTryNumber};

            #[test]
            fn serializes_as_compact_struct_and_propagates_errors() {
                let attempt = TaskAttempt::try_new(TaskTryNumber::FIRST, MaxTaskTries::DEFAULT);
                assert!(attempt.is_ok());
                if let Ok(attempt) = attempt {
                    assert_eq!(
                        serde::Serialize::serialize(&attempt, CompactSerializer { fail_at: None })
                            .ok(),
                        Some(2)
                    );
                    for fail in [0, 1, 999, usize::MAX] {
                        assert!(
                            serde::Serialize::serialize(
                                &attempt,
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
