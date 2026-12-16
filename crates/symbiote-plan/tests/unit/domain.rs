use alloc::borrow::ToOwned;
use alloc::string::{String, ToString};
use alloc::vec;
use core::str::FromStr;

use verin::ClosedSet;

use super::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID,
    MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, MAX_PLAN_YAML_BYTES, PlanFilter, PlanStepKind, PlanTask,
    PlanYaml, TaskAssignee, TaskBranch, TaskDescription, TaskId, TaskStatus, TaskTitle,
    TaskWorktreePath,
};

mod constants {
    use super::*;

    #[test]
    fn capability_constants_are_disjoint_and_bounded() {
        assert_eq!(CAP_PLAN_FORK.as_u16(), 1);
        assert_eq!(CAP_PLAN_JOIN.as_u16(), 2);
        assert_eq!(FIRST_TASK_CAPABILITY_ID, 1001);
        assert_eq!(LAST_TASK_CAPABILITY_ID, 2024);
        assert_eq!(MAX_PLAN_YAML_BYTES, 1_048_576);
        assert_eq!(MAX_PLAN_TASKS, 1024);
        assert_eq!(MAX_DEPENDS_PER_TASK, 64);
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
            use super::super::PlanYaml;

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
            use super::super::TaskId;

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
            use super::super::TaskStatus;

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
            use super::super::PlanFilter;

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
            &[PlanStepKind::PlanFork, PlanStepKind::Task, PlanStepKind::PlanJoin]
        );
        for (idx, &kind) in PlanStepKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(PlanStepKind::verus_from_index(idx), Some(kind));
            assert_eq!(PlanStepKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(PlanStepKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(PlanStepKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
            assert_eq!(kind.is_task(), !kind.is_synthetic());
        }
        assert!(PlanStepKind::PlanFork.is_synthetic());
        assert!(PlanStepKind::Task.is_task());
        assert!(PlanStepKind::PlanJoin.is_synthetic());
        assert_eq!(PlanStepKind::verus_from_index(3), None);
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
            use super::super::PlanStepKind;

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

#[cfg(feature = "serde")]
mod task_title {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::TaskTitle;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<TaskTitle>("123").is_err());
            }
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
            use super::super::super::TaskDescription;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<TaskDescription>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod task_branch {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::TaskBranch;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<TaskBranch>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod task_worktree_path {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::TaskWorktreePath;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<TaskWorktreePath>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod task_assignee {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::TaskAssignee;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<TaskAssignee>("123").is_err());
            }
        }
    }
}
