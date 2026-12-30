use alloc::boxed::Box;
use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use core::str::FromStr;

use symbiote_plan::{
    MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, PlanFilter, PlanTask, TaskAssignee, TaskBranch,
    TaskDescription, TaskGraph, TaskGraphError, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
};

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

#[cfg(feature = "proptest")]
mod arb_task_status {
    use alloc::collections::BTreeSet;
    use proptest::strategy::{Strategy as _, ValueTree as _};
    use proptest::test_runner::TestRunner;

    use super::*;

    #[test]
    fn samples_all_four_task_status_variants_deterministically() -> TestResult {
        let strategy = symbiote_plan::arb_task_status();
        let mut runner = TestRunner::deterministic();
        let mut seen = BTreeSet::new();
        for _ in 0..128 {
            let status = strategy
                .new_tree(&mut runner)
                .map_err(|reason| format!("failed to sample arb_task_status: {reason}"))?
                .current();
            seen.insert(status.as_str());
            if seen.len() == 4 {
                break;
            }
        }
        assert_eq!(seen.len(), 4);
        Ok(())
    }
}

#[cfg(feature = "proptest")]
mod arb_plan_filter {
    use alloc::collections::BTreeSet;
    use proptest::strategy::{Strategy as _, ValueTree as _};
    use proptest::test_runner::TestRunner;

    use super::*;

    #[test]
    fn samples_all_three_plan_filter_variants_deterministically() -> TestResult {
        let strategy = symbiote_plan::arb_plan_filter();
        let mut runner = TestRunner::deterministic();
        let mut seen = BTreeSet::new();
        for _ in 0..64 {
            let filter = strategy
                .new_tree(&mut runner)
                .map_err(|reason| format!("failed to sample arb_plan_filter: {reason}"))?
                .current();
            seen.insert(filter.as_str());
            if seen.len() == 3 {
                break;
            }
        }
        assert_eq!(seen.len(), 3);
        Ok(())
    }
}

#[cfg(feature = "proptest")]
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

        let filter_strategy = symbiote_plan::arb_plan_filter();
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

        let strategy = symbiote_plan::arb_task_graph(1);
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

        let multi_strategy = symbiote_plan::arb_task_graph(2);
        let mut saw_edge = false;
        let mut saw_edgeless_pair = false;
        for _ in 0..64 {
            let graph = multi_strategy
                .new_tree(&mut runner)
                .map_err(|reason| format!("failed to sample multi-task arb_task_graph: {reason}"))?
                .current();
            if graph.len() == 2 {
                if graph.tasks().iter().any(|task| !task.depends_on().is_empty()) {
                    saw_edge = true;
                } else {
                    saw_edgeless_pair = true;
                }
            }
            if saw_edge && saw_edgeless_pair {
                break;
            }
        }
        assert!(saw_edge && saw_edgeless_pair);
        Ok(())
    }
}

mod task_graph {
    use super::*;

    mod try_new {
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
                Err(TaskGraphError::TooManyTasks {
                    count: MAX_PLAN_TASKS + 1,
                    max: MAX_PLAN_TASKS,
                })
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

        #[test]
        fn cycle_detection_excludes_prerequisites_blocked_dependents_and_inter_cycle_chains()
        -> TestResult {
            // Upstream prerequisite + 2-node cycle + blocked downstream dependents (with cross-edge).
            let with_blocked = vec![
                make_task("T-ROOT", TaskStatus::Completed, &[])?,
                make_task("T-A", TaskStatus::Pending, &["T-ROOT", "T-B"])?,
                make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                make_task("T-WAIT-1", TaskStatus::Pending, &["T-B"])?,
                make_task("T-WAIT-2", TaskStatus::Pending, &["T-WAIT-1", "T-A"])?,
            ];
            let mut with_blocked_rev = with_blocked.clone();
            with_blocked_rev.reverse();
            let expected_ab =
                Err(TaskGraphError::CycleDetected { cycle_members: vec![id("T-A")?, id("T-B")?] });
            assert_eq!(TaskGraph::try_new(with_blocked), expected_ab);
            assert_eq!(TaskGraph::try_new(with_blocked_rev), expected_ab);

            // Two cycles connected by a directed chain: C and D belong to neither cycle.
            let bridged = vec![
                make_task("T-A", TaskStatus::Pending, &["T-B"])?,
                make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                make_task("T-C", TaskStatus::Pending, &["T-B"])?,
                make_task("T-D", TaskStatus::Pending, &["T-C"])?,
                make_task("T-E", TaskStatus::Pending, &["T-D", "T-F"])?,
                make_task("T-F", TaskStatus::Pending, &["T-E"])?,
            ];
            let mut bridged_rev = bridged.clone();
            bridged_rev.reverse();
            let expected_bridged = Err(TaskGraphError::CycleDetected {
                cycle_members: vec![id("T-A")?, id("T-B")?, id("T-E")?, id("T-F")?],
            });
            assert_eq!(TaskGraph::try_new(bridged), expected_bridged);
            assert_eq!(TaskGraph::try_new(bridged_rev), expected_bridged);

            // Overlapping figure-8 cycles share a single strongly connected component of size 3.
            let figure_eight = vec![
                make_task("T-A", TaskStatus::Pending, &["T-M"])?,
                make_task("T-B", TaskStatus::Pending, &["T-M"])?,
                make_task("T-M", TaskStatus::Pending, &["T-A", "T-B"])?,
                make_task("T-TAIL", TaskStatus::Pending, &["T-B"])?,
            ];
            assert_eq!(
                TaskGraph::try_new(figure_eight),
                Err(TaskGraphError::CycleDetected {
                    cycle_members: vec![id("T-A")?, id("T-B")?, id("T-M")?],
                })
            );

            // 4-task SCC of overlapping cycles with blocked sink exercises low-link propagation across depth >= 3.
            let four_task_scc = vec![
                make_task("T-1", TaskStatus::Pending, &["T-3"])?,
                make_task("T-2", TaskStatus::Pending, &["T-1"])?,
                make_task("T-3", TaskStatus::Pending, &["T-2", "T-4"])?,
                make_task("T-4", TaskStatus::Pending, &["T-2"])?,
                make_task("T-SINK", TaskStatus::Pending, &["T-3", "T-4"])?,
            ];
            assert_eq!(
                TaskGraph::try_new(four_task_scc),
                Err(TaskGraphError::CycleDetected {
                    cycle_members: vec![id("T-1")?, id("T-2")?, id("T-3")?, id("T-4")?],
                })
            );

            // 1024-task chain at MAX_PLAN_TASKS depth extending from a 2-task cycle.
            let mut deep_chain = Vec::with_capacity(MAX_PLAN_TASKS);
            deep_chain.push(make_task("T-0000", TaskStatus::Pending, &["T-0001"])?);
            deep_chain.push(make_task("T-0001", TaskStatus::Pending, &["T-0000"])?);
            for idx in 2..MAX_PLAN_TASKS {
                let prev = format!("T-{:04}", idx - 1);
                deep_chain.push(make_task(&format!("T-{idx:04}"), TaskStatus::Pending, &[&prev])?);
            }
            let mut deep_chain_rev = deep_chain.clone();
            deep_chain_rev.reverse();
            let expected_deep = Err(TaskGraphError::CycleDetected {
                cycle_members: vec![id("T-0000")?, id("T-0001")?],
            });
            assert_eq!(TaskGraph::try_new(deep_chain), expected_deep);
            assert_eq!(TaskGraph::try_new(deep_chain_rev), expected_deep);
            Ok(())
        }
    }

    mod compiled_budget {
        use super::*;
        use symbiote_plan::{
            PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES, PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS,
        };

        #[test]
        fn computes_exact_counts_for_single_diamond_and_multi_root_multi_leaf_shapes() -> TestResult
        {
            let empty = TaskGraph::try_new(Vec::new())?;
            assert_eq!(empty.compiled_budget(), None);

            let single = TaskGraph::try_new(vec![make_task("T-1", TaskStatus::Pending, &[])?])?;
            assert_eq!(
                single.compiled_budget().map(|b| (
                    *b.places(),
                    *b.transitions(),
                    *b.fork_transitions(),
                    *b.join_transitions(),
                    b.has_fork(),
                    b.has_join(),
                )),
                Some((2, 1, 0, 0, false, false))
            );

            let diamond = TaskGraph::try_new(vec![
                make_task("T-A", TaskStatus::Pending, &[])?,
                make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                make_task("T-C", TaskStatus::Pending, &["T-A"])?,
                make_task("T-D", TaskStatus::Pending, &["T-B", "T-C"])?,
            ])?;
            assert_eq!(
                diamond.compiled_budget().map(|b| (
                    *b.places(),
                    *b.transitions(),
                    b.has_fork(),
                    b.has_join()
                )),
                Some((6, 4, false, false))
            );

            // 3 roots, 3 leaves, 7 tasks, 6 edges: fork + join -> 14 places, 9 transitions.
            let multi = TaskGraph::try_new(vec![
                make_task("R-1", TaskStatus::Pending, &[])?,
                make_task("R-2", TaskStatus::Pending, &[])?,
                make_task("R-3", TaskStatus::Pending, &[])?,
                make_task("MID", TaskStatus::Pending, &["R-1", "R-2", "R-3"])?,
                make_task("L-1", TaskStatus::Pending, &["MID"])?,
                make_task("L-2", TaskStatus::Pending, &["MID"])?,
                make_task("L-3", TaskStatus::Pending, &["MID"])?,
            ])?;
            assert_eq!(
                multi.compiled_budget().map(|b| (
                    *b.places(),
                    *b.transitions(),
                    *b.fork_transitions(),
                    *b.join_transitions(),
                    b.has_fork(),
                    b.has_join(),
                )),
                Some((14, 9, 1, 1, true, true))
            );
            Ok(())
        }

        #[test]
        fn rejects_every_reachable_petri_limit_overflow_and_accepts_exact_bounds() -> TestResult {
            // max_out_degree == 64 fits; 65-child fan with C-000 -> C-001 keeps leaves == 64 so
            // ONLY max_out_degree == 65 triggers None (separated from leaf-count overflow).
            let mut fan64 = vec![make_task("ROOT", TaskStatus::Pending, &[])?];
            for idx in 0..PETRI_MAX_OUTPUT_PLACES {
                fan64.push(make_task(&format!("C-{idx:03}"), TaskStatus::Pending, &["ROOT"])?);
            }
            assert!(TaskGraph::try_new(fan64)?.compiled_budget().is_some());
            let mut fan65_out_only = vec![
                make_task("ROOT", TaskStatus::Pending, &[])?,
                make_task("C-000", TaskStatus::Pending, &["ROOT"])?,
                make_task("C-001", TaskStatus::Pending, &["ROOT", "C-000"])?,
            ];
            for idx in 2..=PETRI_MAX_OUTPUT_PLACES {
                fan65_out_only.push(make_task(
                    &format!("C-{idx:03}"),
                    TaskStatus::Pending,
                    &["ROOT"],
                )?);
            }
            assert_eq!(TaskGraph::try_new(fan65_out_only)?.compiled_budget(), None);

            // roots == 64 fits; 65 roots with a sink consuming R-000 and R-001 keeps leaves == 64
            // so ONLY roots == 65 triggers None (separated from leaf-count overflow).
            let mut roots64 = Vec::with_capacity(PETRI_MAX_OUTPUT_PLACES + 2);
            for idx in 0..PETRI_MAX_OUTPUT_PLACES {
                roots64.push(make_task(&format!("R-{idx:03}"), TaskStatus::Pending, &[])?);
            }
            assert!(TaskGraph::try_new(roots64.clone())?.compiled_budget().is_some());
            roots64.push(make_task("R-OVER", TaskStatus::Pending, &[])?);
            roots64.push(make_task("SINK", TaskStatus::Pending, &["R-000", "R-001"])?);
            assert_eq!(TaskGraph::try_new(roots64)?.compiled_budget(), None);

            // leaves == 65 (with max_out_degree <= 33 and roots == 1) returns None.
            let mut wide_leaves = vec![
                make_task("R0", TaskStatus::Pending, &[])?,
                make_task("M1", TaskStatus::Pending, &["R0"])?,
                make_task("M2", TaskStatus::Pending, &["R0"])?,
            ];
            for idx in 0..=PETRI_MAX_INPUT_PORTS {
                let parent = if idx < 33 { "M1" } else { "M2" };
                wide_leaves.push(make_task(
                    &format!("L-{idx:03}"),
                    TaskStatus::Pending,
                    &[parent],
                )?);
            }
            assert_eq!(TaskGraph::try_new(wide_leaves)?.compiled_budget(), None);

            // 1023-task chain has 1024 places and 1023 transitions (fits exact place bound).
            let mut chain1023 = Vec::with_capacity(PETRI_MAX_TRANSITIONS);
            for idx in 0..(PETRI_MAX_PLACES - 1) {
                let prev = (idx > 0).then(|| format!("CH-{:04}", idx - 1));
                let deps: Vec<&str> = prev.as_deref().into_iter().collect();
                chain1023.push(make_task(&format!("CH-{idx:04}"), TaskStatus::Pending, &deps)?);
            }
            assert_eq!(
                TaskGraph::try_new(chain1023.clone())?
                    .compiled_budget()
                    .map(|b| (*b.places(), *b.transitions())),
                Some((PETRI_MAX_PLACES, PETRI_MAX_PLACES - 1))
            );
            // 1024-task chain exceeds PETRI_MAX_PLACES (2 + 1023 = 1025).
            chain1023.push(make_task("CH-1023", TaskStatus::Pending, &["CH-1022"])?);
            assert_eq!(TaskGraph::try_new(chain1023)?.compiled_budget(), None);

            // 1024 tasks in two 512-task chains: 1024 + fork + join = 1026 > PETRI_MAX_TRANSITIONS.
            let mut two_chains = Vec::with_capacity(PETRI_MAX_TRANSITIONS);
            for branch in 0..2usize {
                for idx in 0..512usize {
                    let prev = (idx > 0).then(|| format!("B{branch}-{:03}", idx - 1));
                    let deps: Vec<&str> = prev.as_deref().into_iter().collect();
                    two_chains.push(make_task(
                        &format!("B{branch}-{idx:03}"),
                        TaskStatus::Pending,
                        &deps,
                    )?);
                }
            }
            assert_eq!(TaskGraph::try_new(two_chains)?.compiled_budget(), None);
            Ok(())
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_plan::TaskGraph;

            #[test]
            fn rejects_non_object_wire_values() {
                assert!(serde_json::from_str::<TaskGraph>("123").is_err());
            }
        }
    }
}
