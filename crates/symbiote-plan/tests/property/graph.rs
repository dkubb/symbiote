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
        }
    }
}
