use alloc::format;
use alloc::vec::Vec;
use core::str::FromStr;

use proptest::prelude::*;

use crate::domain::{PlanFilter, PlanTask, TaskId, TaskStatus, TaskTitle};

use super::TaskGraph;

proptest! {
    #[test]
    fn random_acyclic_dag_produces_permutation_invariant_canonical_order(
        n in 1usize..12,
        edge_mask in prop::collection::vec(any::<bool>(), 0..66),
        statuses in prop::collection::vec(0usize..4, 1..12),
    ) {
        let status_table = [
            TaskStatus::Pending,
            TaskStatus::Active,
            TaskStatus::Completed,
            TaskStatus::Error,
        ];
        let mut forward_tasks = Vec::with_capacity(n);
        let mut bit_idx = 0usize;
        for i in 0..n {
            let mut deps = Vec::new();
            for j in 0..i {
                if bit_idx < edge_mask.len()
                    && edge_mask[bit_idx]
                    && let Ok(dep_id) = TaskId::from_str(&format!("T-{j:02}"))
                {
                    deps.push(dep_id);
                }
                bit_idx += 1;
            }
            if let (Ok(tid), Ok(title)) = (
                TaskId::from_str(&format!("T-{i:02}")),
                TaskTitle::from_str(&format!("Task {i}")),
            ) {
                let st = status_table[statuses[i % statuses.len()]];
                forward_tasks.push(PlanTask::new(tid, title, st).with_depends_on(deps));
            }
        }
        let mut reversed_tasks = forward_tasks.clone();
        reversed_tasks.reverse();

        let g_fwd = TaskGraph::try_new(forward_tasks);
        let g_rev = TaskGraph::try_new(reversed_tasks);
        prop_assert_eq!(&g_fwd, &g_rev);

        if let Ok(g) = g_fwd {
            let pending = g.filter(PlanFilter::PendingOnly);
            let runnable = g.filter(PlanFilter::Runnable);
            prop_assert!(pending.len() <= runnable.len());
            prop_assert!(runnable.len() <= g.len());
            for task in pending.tasks() {
                prop_assert!(runnable.get(task.id()).is_some());
            }
        }
    }

    #[test]
    fn arb_task_graph_always_satisfies_filter_monotonicity_and_topological_order(
        graph in super::arb_task_graph(12),
        filter in super::arb_plan_filter(),
    ) {
        prop_assert!(!graph.is_empty());
        let filtered = graph.filter(filter);
        prop_assert!(filtered.len() <= graph.len());
        for (idx, task) in filtered.tasks().iter().enumerate() {
            for dep in task.depends_on() {
                let dep_idx = filtered.index_of(dep);
                prop_assert!(dep_idx.is_some_and(|d| d < idx));
            }
            for dependent_id in filtered.dependents(task.id()) {
                let dependent = filtered.get(dependent_id);
                prop_assert!(
                    dependent.is_some_and(|t| t.depends_on().iter().any(|d| d == task.id()))
                );
            }
        }
        let budget = filtered.compiled_budget();
        prop_assert_eq!(budget.is_some(), !filtered.is_empty());

        #[cfg(feature = "serde")]
        {
            let wire = serde_json::to_string(&filtered);
            prop_assert!(wire.is_ok());
            if let Ok(json) = wire {
                let decoded = serde_json::from_str::<TaskGraph>(&json).ok();
                prop_assert_eq!(decoded.as_ref(), Some(&filtered));
            }
        }
    }

    #[test]
    fn graph_validation_rejects_every_structural_violation_and_formats_cycles(
        cycle_len in 2usize..=5,
        extra_tasks in 1usize..=4,
    ) {
        use alloc::string::ToString;

        use crate::domain::{MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS};
        use crate::graph::TaskGraphError;

        let make_task = |name: &str, deps: Vec<TaskId>| -> Option<PlanTask> {
            let tid = TaskId::from_str(name).ok()?;
            let title = TaskTitle::from_str(name).ok()?;
            Some(PlanTask::new(tid, title, TaskStatus::Pending).with_depends_on(deps))
        };

        // Cycle of length `cycle_len` -> CycleDetected with Display listing all members.
        let mut cyc = Vec::with_capacity(cycle_len);
        for i in 0..cycle_len {
            let prev = (i + cycle_len - 1) % cycle_len;
            if let (Ok(dep), Some(task)) = (
                TaskId::from_str(&format!("C-{prev:02}")),
                TaskId::from_str(&format!("C-{i:02}"))
                    .ok()
                    .and_then(|_| make_task(&format!("C-{i:02}"), Vec::new())),
            ) {
                cyc.push(task.with_depends_on(alloc::vec![dep]));
            }
        }
        let cyc_err = TaskGraph::try_new(cyc);
        let is_cycle = matches!(cyc_err, Err(TaskGraphError::CycleDetected { .. }));
        prop_assert!(is_cycle);
        if let Err(err) = cyc_err {
            use core::fmt::Write as _;

            struct FailAfter(usize);
            impl core::fmt::Write for FailAfter {
                fn write_str(&mut self, _s: &str) -> core::fmt::Result {
                    if self.0 == 0 {
                        Err(core::fmt::Error)
                    } else {
                        self.0 -= 1;
                        Ok(())
                    }
                }
            }

            let rendered = err.to_string();
            prop_assert!(rendered.contains("C-00, C-01"));
            for limit in 0..=4 {
                let mut sink = FailAfter(limit);
                let _ = write!(sink, "{err}");
            }
        }

        // DuplicateTaskId, SelfDependency, DuplicateDependency, UnknownDependency.
        if let (Some(t_a), Some(t_b), Ok(id_a), Ok(id_missing)) = (
            make_task("T-A", Vec::new()),
            make_task("T-B", Vec::new()),
            TaskId::from_str("T-A"),
            TaskId::from_str("T-MISSING"),
        ) {
            let is_dup_id = matches!(
                TaskGraph::try_new(alloc::vec![t_a.clone(), t_a.clone()]),
                Err(TaskGraphError::DuplicateTaskId(_))
            );
            let is_self_dep = matches!(
                TaskGraph::try_new(alloc::vec![t_a.clone().with_depends_on(alloc::vec![id_a.clone()])]),
                Err(TaskGraphError::SelfDependency(_))
            );
            let is_dup_dep = matches!(
                TaskGraph::try_new(alloc::vec![
                    t_a.clone(),
                    t_b.clone().with_depends_on(alloc::vec![id_a.clone(), id_a])
                ]),
                Err(TaskGraphError::DuplicateDependency { .. })
            );
            let is_unk_dep = matches!(
                TaskGraph::try_new(alloc::vec![t_b.with_depends_on(alloc::vec![id_missing])]),
                Err(TaskGraphError::UnknownDependency { .. })
            );
            prop_assert!(is_dup_id && is_self_dep && is_dup_dep && is_unk_dep);

            #[cfg(feature = "serde")]
            {
                let bad_json = "[{\"id\":\"T-A\",\"title\":\"A\",\"status\":\"pending\",\"depends_on\":[\"T-A\"]}]";
                prop_assert!(serde_json::from_str::<TaskGraph>(bad_json).is_err());
                prop_assert!(serde_json::from_str::<TaskGraph>("not-an-array").is_err());
            }
        }

        // TooManyDependencies (> 64 deps).
        let mut many_deps = Vec::with_capacity(MAX_DEPENDS_PER_TASK + 1);
        for i in 0..=MAX_DEPENDS_PER_TASK {
            if let Ok(id) = TaskId::from_str(&format!("D-{i:03}")) {
                many_deps.push(id);
            }
        }
        if let Some(over_dep) = make_task("T-OVER", many_deps) {
            let is_over_deps = matches!(
                TaskGraph::try_new(alloc::vec![over_dep]),
                Err(TaskGraphError::TooManyDependencies { .. })
            );
            prop_assert!(is_over_deps);
        }

        // TooManyTasks (> 1024 tasks) — only check once on extra_tasks == 1 to stay super fast.
        if extra_tasks == 1 {
            let mut too_many = Vec::with_capacity(MAX_PLAN_TASKS + 1);
            for i in 0..=MAX_PLAN_TASKS {
                if let Some(t) = make_task(&format!("M-{i:04}"), Vec::new()) {
                    too_many.push(t);
                }
            }
            let is_too_many = matches!(
                TaskGraph::try_new(too_many),
                Err(TaskGraphError::TooManyTasks { .. })
            );
            prop_assert!(is_too_many);
        }

        // build_proptest_task_graph with truncated edge_mask exercises bit_idx >= edge_mask.len().
        let built = super::build_proptest_task_graph(
            &[TaskStatus::Pending, TaskStatus::Active, TaskStatus::Completed],
            &[],
            &[0, 15, 0],
            true,
        );
        prop_assert!(built.is_some_and(|g| g.len() == 3));
    }
}
