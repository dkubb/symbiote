use alloc::boxed::Box;
use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use core::str::FromStr;

use crate::domain::{
    MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, PlanFilter, PlanTask, TaskAssignee, TaskBranch,
    TaskDescription, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
};

use super::{TaskGraph, TaskGraphError};

type TestResult = Result<(), Box<dyn Error>>;

fn id(raw: &str) -> Result<TaskId, Box<dyn Error>> {
    Ok(TaskId::from_str(raw)?)
}

fn make_task(raw_id: &str, status: TaskStatus, deps: &[&str]) -> Result<PlanTask, Box<dyn Error>> {
    let tid = id(raw_id)?;
    let title = TaskTitle::try_new(format!("Title {raw_id}"))?;
    let mut dep_ids = Vec::with_capacity(deps.len());
    for d in deps {
        dep_ids.push(id(d)?);
    }
    Ok(PlanTask::new(tid, title, status).with_depends_on(dep_ids))
}

mod task_graph_error {
    use super::*;

    #[test]
    fn formats_every_variant_clearly() -> TestResult {
        let t1 = id("T-1")?;
        let t2 = id("T-2")?;
        assert!(
            TaskGraphError::TooManyTasks { count: 1025, max: MAX_PLAN_TASKS }
                .to_string()
                .contains("1025")
        );
        assert!(
            TaskGraphError::TooManyDependencies {
                task_id: t1.clone(),
                count: 65,
                max: MAX_DEPENDS_PER_TASK,
            }
            .to_string()
            .contains("T-1")
        );
        assert!(TaskGraphError::DuplicateTaskId(t1.clone()).to_string().contains("duplicate"));
        assert!(TaskGraphError::SelfDependency(t1.clone()).to_string().contains("itself"));
        assert!(
            TaskGraphError::DuplicateDependency { task_id: t1.clone(), dependency: t2.clone() }
                .to_string()
                .contains("T-2")
        );
        assert!(
            TaskGraphError::UnknownDependency { task_id: t1.clone(), dependency: t2.clone() }
                .to_string()
                .contains("unknown")
        );
        assert!(
            TaskGraphError::CycleDetected { cycle_members: vec![t1.clone(), t2.clone()] }
                .to_string()
                .contains("T-1, T-2")
        );

        let cycle_err = TaskGraphError::CycleDetected { cycle_members: vec![t1, t2] };
        // `thiserror` writes the prefix (1 write), then `CycleMembersDisplay` writes
        // first id (write 2), separator `", "` (write 3), and second id (write 4).
        let mut fail_on_first_id = FailAfter { remaining: 1 };
        assert!(core::fmt::write(&mut fail_on_first_id, format_args!("{cycle_err}")).is_err());
        let mut fail_on_separator = FailAfter { remaining: 2 };
        assert!(core::fmt::write(&mut fail_on_separator, format_args!("{cycle_err}")).is_err());
        Ok(())
    }

    struct FailAfter {
        remaining: usize,
    }

    impl core::fmt::Write for FailAfter {
        fn write_str(&mut self, _s: &str) -> core::fmt::Result {
            if self.remaining == 0 {
                return Err(core::fmt::Error);
            }
            self.remaining -= 1;
            Ok(())
        }
    }
}

mod validation {
    use super::*;

    #[test]
    fn accepts_empty_and_sorts_diamond_in_canonical_order() -> TestResult {
        let empty = TaskGraph::try_new(Vec::new())?;
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.compiled_budget(), None);

        // Supply in reverse order to prove canonical Kahn-lexicographic output order.
        let g = TaskGraph::try_new(vec![
            make_task("T-D", TaskStatus::Pending, &["T-C", "T-B"])?,
            make_task("T-C", TaskStatus::Pending, &["T-A"])?,
            make_task("T-B", TaskStatus::Pending, &["T-A"])?,
            make_task("T-A", TaskStatus::Completed, &[])?,
        ])?;
        let ids: Vec<&str> = g.tasks().iter().map(|t| t.id().as_str()).collect();
        assert_eq!(ids, vec!["T-A", "T-B", "T-C", "T-D"]);
        assert_eq!(g.len(), 4);
        assert!(!g.is_empty());
        assert_eq!(g.get(&id("T-D")?).map(|t| t.depends_on().len()), Some(2));
        assert_eq!(g.get(&id("T-NOPE")?), None);
        assert_eq!(g.index_of(&id("T-A")?), Some(0));
        let tb = id("T-B")?;
        let tc = id("T-C")?;
        assert_eq!(g.dependents(&id("T-A")?), vec![&tb, &tc]);
        assert_eq!(g.degree_counts(), (4, 4, 1, 1, 2, 2));
        assert_eq!(g.compiled_budget().map(|b| (*b.places(), *b.transitions())), Some((6, 4)));

        #[cfg(feature = "serde")]
        {
            let encoded = serde_json::to_string(&g)?;
            assert_eq!(serde_json::from_str::<TaskGraph>(&encoded)?, g);
        }
        Ok(())
    }

    #[test]
    fn rejects_duplicates_self_deps_unknown_deps_cycles_and_overflows() -> TestResult {
        assert_eq!(
            TaskGraph::try_new(vec![
                make_task("T-1", TaskStatus::Pending, &[])?,
                make_task("T-1", TaskStatus::Pending, &[])?,
            ]),
            Err(TaskGraphError::DuplicateTaskId(id("T-1")?))
        );

        assert_eq!(
            TaskGraph::try_new(vec![make_task("T-1", TaskStatus::Pending, &["T-1"])?]),
            Err(TaskGraphError::SelfDependency(id("T-1")?))
        );

        assert_eq!(
            TaskGraph::try_new(vec![
                make_task("T-1", TaskStatus::Pending, &[])?,
                make_task("T-2", TaskStatus::Pending, &["T-1", "T-1"])?,
            ]),
            Err(TaskGraphError::DuplicateDependency {
                task_id: id("T-2")?,
                dependency: id("T-1")?,
            })
        );

        assert_eq!(
            TaskGraph::try_new(vec![make_task("T-2", TaskStatus::Pending, &["T-MISSING"])?]),
            Err(TaskGraphError::UnknownDependency {
                task_id: id("T-2")?,
                dependency: id("T-MISSING")?,
            })
        );

        assert_eq!(
            TaskGraph::try_new(vec![
                make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                make_task("T-A", TaskStatus::Pending, &["T-B"])?,
            ]),
            Err(TaskGraphError::CycleDetected { cycle_members: vec![id("T-A")?, id("T-B")?] })
        );

        let mut too_many = Vec::with_capacity(MAX_PLAN_TASKS + 1);
        for i in 0..=MAX_PLAN_TASKS {
            too_many.push(make_task(&format!("T-{i}"), TaskStatus::Pending, &[])?);
        }
        assert_eq!(
            TaskGraph::try_new(too_many),
            Err(TaskGraphError::TooManyTasks { count: MAX_PLAN_TASKS + 1, max: MAX_PLAN_TASKS })
        );

        let mut dep_tasks = Vec::with_capacity(MAX_DEPENDS_PER_TASK + 2);
        for i in 0..=MAX_DEPENDS_PER_TASK {
            dep_tasks.push(make_task(&format!("D-{i}"), TaskStatus::Completed, &[])?);
        }
        let many_dep_ids: Vec<TaskId> = dep_tasks.iter().map(|t| t.id().clone()).collect();
        let heavy =
            PlanTask::new(id("T-HEAVY")?, TaskTitle::from_str("Heavy")?, TaskStatus::Pending)
                .with_depends_on(many_dep_ids);
        dep_tasks.push(heavy);
        assert_eq!(
            TaskGraph::try_new(dep_tasks),
            Err(TaskGraphError::TooManyDependencies {
                task_id: id("T-HEAVY")?,
                count: MAX_DEPENDS_PER_TASK + 1,
                max: MAX_DEPENDS_PER_TASK,
            })
        );
        Ok(())
    }
}

mod filtering {
    use super::*;

    #[test]
    fn extracts_all_runnable_and_pending_only_subgraphs_with_metadata() -> TestResult {
        let rich_pending = PlanTask::new(
            id("T-PEND-OK")?,
            TaskTitle::from_str("Pending ready")?,
            TaskStatus::Pending,
        )
        .with_depends_on(vec![id("T-DONE")?])
        .with_description(TaskDescription::from_str("Ready work")?)
        .with_git_branch(TaskBranch::from_str("dkubb/add/ready")?)
        .with_git_worktree_path(TaskWorktreePath::from_str("worktrees/ready")?)
        .with_assignee(TaskAssignee::from_str("worker-1")?);

        let g = TaskGraph::try_new(vec![
            make_task("T-DONE", TaskStatus::Completed, &[])?,
            make_task("T-ACT", TaskStatus::Active, &["T-DONE"])?,
            make_task("T-PEND-AFTER-ACT", TaskStatus::Pending, &["T-ACT"])?,
            rich_pending,
            make_task("T-ERR", TaskStatus::Error, &["T-DONE"])?,
            make_task("T-BLOCKED-BY-ERR", TaskStatus::Pending, &["T-ERR"])?,
        ])?;

        let all = g.filter(PlanFilter::All);
        assert_eq!(all, g);

        let runnable = g.filter(PlanFilter::Runnable);
        let run_ids: Vec<&str> = runnable.tasks().iter().map(|t| t.id().as_str()).collect();
        assert_eq!(run_ids, vec!["T-ACT", "T-PEND-AFTER-ACT", "T-PEND-OK"]);
        assert_eq!(runnable.get(&id("T-ACT")?).map(PlanTask::depends_on), Some(&[][..]));
        let t_act = id("T-ACT")?;
        assert_eq!(
            runnable.get(&id("T-PEND-AFTER-ACT")?).map(PlanTask::depends_on),
            Some(&[t_act][..])
        );
        let kept = runnable.get(&id("T-PEND-OK")?);
        assert_eq!(
            kept.and_then(|t| t.description().map(TaskDescription::as_str)),
            Some("Ready work")
        );
        assert_eq!(
            kept.and_then(|t| t.git_branch().map(TaskBranch::as_str)),
            Some("dkubb/add/ready")
        );
        assert_eq!(
            kept.and_then(|t| t.git_worktree_path().map(TaskWorktreePath::as_str)),
            Some("worktrees/ready")
        );
        assert_eq!(kept.and_then(|t| t.assignee().map(TaskAssignee::as_str)), Some("worker-1"));

        let pending = g.filter(PlanFilter::PendingOnly);
        let pend_ids: Vec<&str> = pending.tasks().iter().map(|t| t.id().as_str()).collect();
        assert_eq!(pend_ids, vec!["T-PEND-OK"]);
        Ok(())
    }
}

mod arb_task_graph {
    use alloc::collections::BTreeSet;
    use proptest::strategy::{Strategy as _, ValueTree as _};
    use proptest::test_runner::TestRunner;

    use super::*;

    fn metadata_mask(task: &PlanTask) -> u8 {
        u8::from(task.description().is_some())
            | (u8::from(task.git_branch().is_some()) << 1)
            | (u8::from(task.git_worktree_path().is_some()) << 2)
            | (u8::from(task.assignee().is_some()) << 3)
    }

    #[test]
    fn reaches_all_sixteen_legal_one_task_metadata_combinations() -> TestResult {
        let mut legal = BTreeSet::new();
        for flag in 0..16u8 {
            let mut task =
                PlanTask::new(id("T-00")?, TaskTitle::from_str("Test")?, TaskStatus::Pending);
            if flag & 1 != 0 {
                task = task.with_description(TaskDescription::from_str("desc")?);
            }
            if flag & 2 != 0 {
                task = task.with_git_branch(TaskBranch::from_str("branch")?);
            }
            if flag & 4 != 0 {
                task = task.with_git_worktree_path(TaskWorktreePath::from_str("path")?);
            }
            if flag & 8 != 0 {
                task = task.with_assignee(TaskAssignee::from_str("worker")?);
            }
            let graph = TaskGraph::try_new(vec![task])?;
            legal.insert(metadata_mask(&graph.tasks()[0]));
        }
        assert_eq!(legal.len(), 16);

        let mut supported = BTreeSet::new();
        for flag in 0..super::super::TASK_METADATA_FLAG_COMBINATIONS {
            for reversed in [false, true] {
                let graph = super::super::build_proptest_task_graph(
                    &[TaskStatus::Pending],
                    &[],
                    &[flag],
                    reversed,
                )
                .ok_or("one-task generator must produce a valid TaskGraph")?;
                supported.insert(metadata_mask(&graph.tasks()[0]));
            }
        }
        assert_eq!(supported, legal);

        let short_mask_graph = super::super::build_proptest_task_graph(
            &[TaskStatus::Pending, TaskStatus::Pending],
            &[],
            &[0, 15],
            false,
        )
        .ok_or("two-task generator with empty edge_mask must succeed")?;
        assert_eq!(short_mask_graph.tasks().len(), 2);

        let edge_off_graph = super::super::build_proptest_task_graph(
            &[TaskStatus::Pending, TaskStatus::Pending],
            &[false],
            &[0, 0],
            false,
        )
        .ok_or("two-task generator with false edge_mask must succeed")?;
        assert_eq!(edge_off_graph.tasks()[1].depends_on().len(), 0);

        let edge_on_graph = super::super::build_proptest_task_graph(
            &[TaskStatus::Pending, TaskStatus::Pending],
            &[true],
            &[0, 0],
            false,
        )
        .ok_or("two-task generator with true edge_mask must succeed")?;
        assert_eq!(edge_on_graph.tasks()[1].depends_on().len(), 1);

        let filter_strategy = super::super::arb_plan_filter();
        let mut filter_runner = TestRunner::deterministic();
        let mut seen_filters = BTreeSet::new();
        for _ in 0..64 {
            let filter = filter_strategy
                .new_tree(&mut filter_runner)
                .map_err(|reason| format!("failed to sample arb_plan_filter: {reason}"))?
                .current();
            seen_filters.insert(filter.as_str());
            if seen_filters.len() == 3 {
                break;
            }
        }
        assert_eq!(seen_filters.len(), 3);

        let strategy = super::super::arb_task_graph(1);
        let mut runner = TestRunner::deterministic();
        let mut sampled = BTreeSet::new();
        for _ in 0..512 {
            let graph = strategy
                .new_tree(&mut runner)
                .map_err(|reason| format!("failed to sample arb_task_graph: {reason}"))?
                .current();
            sampled.insert(metadata_mask(&graph.tasks()[0]));
            if sampled.len() == 16 {
                break;
            }
        }
        assert_eq!(sampled, legal);
        Ok(())
    }
}

#[cfg(feature = "serde")]
mod task_graph {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::TaskGraph;

            #[test]
            fn rejects_non_object_wire_values() {
                assert!(serde_json::from_str::<TaskGraph>("123").is_err());
            }
        }
    }
}
