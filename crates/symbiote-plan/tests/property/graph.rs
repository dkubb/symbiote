use alloc::format;
use alloc::vec::Vec;
use core::str::FromStr;

use proptest::prelude::*;

use symbiote_plan::{PlanFilter, PlanTask, TaskGraph, TaskId, TaskStatus, TaskTitle};

mod task_graph {
    use super::*;

    mod try_new {
        use super::*;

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
                    let all = g.filter(PlanFilter::All);
                    let pending = g.filter(PlanFilter::PendingOnly);
                    let runnable = g.filter(PlanFilter::Runnable);
                    prop_assert_eq!(all.len(), g.len());
                    prop_assert!(pending.len() <= runnable.len());
                    prop_assert!(runnable.len() <= g.len());
                    for task in pending.tasks() {
                        prop_assert!(runnable.get(task.id()).is_some());
                    }
                    for (idx, task) in g.tasks().iter().enumerate() {
                        for dep in task.depends_on() {
                            prop_assert!(g.index_of(dep).is_some_and(|d| d < idx));
                        }
                        for dependent_id in g.dependents(task.id()) {
                            prop_assert!(
                                g.get(dependent_id)
                                    .is_some_and(|t| t.depends_on().iter().any(|d| d == task.id()))
                            );
                        }
                    }
                    prop_assert_eq!(pending.compiled_budget().is_some(), !pending.is_empty());
                    prop_assert!(g.compiled_budget().is_some());
                    #[cfg(feature = "serde")]
                    {
                        let wire = serde_json::to_string(&g);
                        prop_assert!(wire.is_ok());
                        if let Ok(json) = wire {
                            let decoded = serde_json::from_str::<TaskGraph>(&json).ok();
                            prop_assert_eq!(decoded.as_ref(), Some(&g));
                        }
                    }
                }
            }

            #[test]
            fn graph_validation_rejects_every_structural_violation_and_formats_cycles(
                cycle_len in 2usize..=5,
                extra_tasks in 1usize..=4,
            ) {
                use alloc::string::ToString;

                use symbiote_plan::{MAX_DEPENDS_PER_TASK, MAX_PLAN_TASKS, TaskGraphError};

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
            }

            #[test]
            fn cycle_detection_matches_exact_self_reachability_oracle(
                n in 2usize..=9,
                threshold in prop_oneof![Just(12u8), Just(20u8), Just(30u8), Just(45u8)],
                rolls in prop::collection::vec(0u8..100u8, 72),
            ) {
                use symbiote_plan::TaskGraphError;

                let mut adj = alloc::vec![alloc::vec![false; n]; n];
                let mut roll_idx = 0usize;
                for (task_idx, row) in adj.iter_mut().enumerate() {
                    for (dep_idx, cell) in row.iter_mut().enumerate() {
                        if task_idx != dep_idx {
                            *cell = rolls[roll_idx % rolls.len()] < threshold;
                            roll_idx += 1;
                        }
                    }
                }

                let mut tasks = Vec::with_capacity(n);
                let mut ids = Vec::with_capacity(n);
                for i in 0..n {
                    let Ok(tid) = TaskId::from_str(&format!("N-{i:02}")) else {
                        return Err(proptest::test_runner::TestCaseError::fail("valid task id"));
                    };
                    ids.push(tid);
                }
                for i in 0..n {
                    let Ok(title) = TaskTitle::from_str(&format!("Node {i}")) else {
                        return Err(proptest::test_runner::TestCaseError::fail("valid task title"));
                    };
                    let deps: Vec<TaskId> =
                        (0..n).filter(|&dep| adj[i][dep]).map(|dep| ids[dep].clone()).collect();
                    tasks.push(PlanTask::new(ids[i].clone(), title, TaskStatus::Pending).with_depends_on(deps));
                }

                // Independent non-circular transitive closure oracle: `reach[u][v]` holds iff
                // `u` can reach `v` via a non-empty directed path of dependencies.
                let mut reach = adj;
                for k in 0..n {
                    for i in 0..n {
                        if reach[i][k] {
                            for j in 0..n {
                                if reach[k][j] {
                                    reach[i][j] = true;
                                }
                            }
                        }
                    }
                }
                let mut expected_cycle_members: Vec<TaskId> =
                    (0..n).filter(|&i| reach[i][i]).map(|i| ids[i].clone()).collect();
                expected_cycle_members.sort();

                let mut reversed_tasks = tasks.clone();
                reversed_tasks.reverse();
                let fwd_result = TaskGraph::try_new(tasks);
                let rev_result = TaskGraph::try_new(reversed_tasks);
                prop_assert_eq!(&fwd_result, &rev_result);

                if expected_cycle_members.is_empty() {
                    prop_assert!(fwd_result.is_ok());
                } else {
                    prop_assert_eq!(
                        fwd_result,
                        Err(TaskGraphError::CycleDetected { cycle_members: expected_cycle_members })
                    );
                }
            }
        }
    }

    mod filter {
        use super::*;
        use symbiote_plan::{TaskAssignee, TaskBranch, TaskDescription, TaskWorktreePath};

        proptest! {
            #[test]
            fn preserves_optional_task_metadata_across_filters(
                has_desc in any::<bool>(),
                has_branch in any::<bool>(),
                has_worktree in any::<bool>(),
                has_assignee in any::<bool>(),
                filter_idx in 0usize..3,
            ) {
                let filters = [PlanFilter::All, PlanFilter::Runnable, PlanFilter::PendingOnly];
                let filter = filters[filter_idx];
                let Ok(tid) = TaskId::from_str("T-META") else {
                    return Err(proptest::test_runner::TestCaseError::fail("valid task id"));
                };
                let Ok(title) = TaskTitle::from_str("Metadata task") else {
                    return Err(proptest::test_runner::TestCaseError::fail("valid task title"));
                };
                let mut task = PlanTask::new(tid.clone(), title, TaskStatus::Pending);
                if has_desc {
                    let Ok(desc) = TaskDescription::from_str("Check metadata") else {
                        return Err(proptest::test_runner::TestCaseError::fail("valid description"));
                    };
                    task = task.with_description(desc);
                }
                if has_branch {
                    let Ok(branch) = TaskBranch::from_str("dkubb/fix/meta") else {
                        return Err(proptest::test_runner::TestCaseError::fail("valid branch"));
                    };
                    task = task.with_git_branch(branch);
                }
                if has_worktree {
                    let Ok(wt) = TaskWorktreePath::from_str("worktrees/meta") else {
                        return Err(proptest::test_runner::TestCaseError::fail("valid worktree"));
                    };
                    task = task.with_git_worktree_path(wt);
                }
                if has_assignee {
                    let Ok(assignee) = TaskAssignee::from_str("worker-1") else {
                        return Err(proptest::test_runner::TestCaseError::fail("valid assignee"));
                    };
                    task = task.with_assignee(assignee);
                }
                let Ok(graph) = TaskGraph::try_new(alloc::vec![task.clone()]) else {
                    return Err(proptest::test_runner::TestCaseError::fail("valid graph"));
                };
                let filtered = graph.filter(filter);
                prop_assert_eq!(filtered.get(&tid), Some(&task));
            }
        }
    }

    mod compiled_budget {
        use super::*;
        use symbiote_plan::{
            MAX_COMPILED_PLAN_TICKS, PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES,
            PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS,
        };

        proptest! {
            #[test]
            fn matches_exact_place_transition_and_overflow_bounds_across_dags(
                n in 0usize..=12,
                edge_mask in prop::collection::vec(any::<bool>(), 0..66),
                overflow_kind in 0u8..=4,
            ) {
                let mut tasks = Vec::with_capacity(n);
                let mut bit = 0usize;
                let mut edges = 0usize;
                let mut dep_counts = alloc::vec![0usize; n];
                let mut in_counts = alloc::vec![0usize; n];
                for (i, in_count) in in_counts.iter_mut().enumerate().take(n) {
                    let mut deps = Vec::new();
                    for (j, dep_count) in dep_counts.iter_mut().enumerate().take(i) {
                        if bit < edge_mask.len() && edge_mask[bit] {
                            let Ok(dep_id) = TaskId::from_str(&format!("B-{j:02}")) else {
                                return Err(proptest::test_runner::TestCaseError::fail(
                                    "valid dep id",
                                ));
                            };
                            deps.push(dep_id);
                            edges += 1;
                            *dep_count += 1;
                            *in_count += 1;
                        }
                        bit += 1;
                    }
                    let (Ok(tid), Ok(title)) = (
                        TaskId::from_str(&format!("B-{i:02}")),
                        TaskTitle::from_str(&format!("Budget {i}")),
                    ) else {
                        return Err(proptest::test_runner::TestCaseError::fail(
                            "valid task id and title",
                        ));
                    };
                    tasks.push(
                        PlanTask::new(tid, title, TaskStatus::Pending).with_depends_on(deps),
                    );
                }
                let graph = TaskGraph::try_new(tasks);
                prop_assert!(graph.is_ok());
                if let Ok(graph) = graph {
                    let budget = graph.compiled_budget();
                    if n == 0 {
                        prop_assert_eq!(budget, None);
                    } else {
                        let roots = in_counts.iter().filter(|&&c| c == 0).count();
                        let leaves = dep_counts.iter().filter(|&&c| c == 0).count();
                        let fork = usize::from(roots > 1);
                        let join = usize::from(leaves > 1);
                        let expected_places = 2
                            + edges
                            + if roots > 1 { roots } else { 0 }
                            + if leaves > 1 { leaves } else { 0 };
                        let expected_transitions = n + fork + join;
                        prop_assert!(budget.is_some());
                        if let Some(budget) = budget {
                            prop_assert_eq!(*budget.places(), expected_places);
                            prop_assert_eq!(*budget.transitions(), expected_transitions);
                            prop_assert_eq!(*budget.fork_transitions(), fork);
                            prop_assert_eq!(*budget.join_transitions(), join);
                            prop_assert!(budget.worst_case_clean_ticks() <= MAX_COMPILED_PLAN_TICKS);
                        }
                    }
                }

                // Exercise every reachable overflow boundary independently returning None
                // while asserting TaskGraph::try_new succeeds before inspecting compiled_budget().
                match overflow_kind {
                    0 => {
                        // max_out_degree == 65 with C-000 -> C-001 keeps leaves == 64 and roots == 1.
                        let mut fan = Vec::with_capacity(PETRI_MAX_OUTPUT_PLACES + 2);
                        let (Ok(rid), Ok(c0), Ok(c1), Ok(title)) = (
                            TaskId::from_str("R"),
                            TaskId::from_str("F-000"),
                            TaskId::from_str("F-001"),
                            TaskTitle::from_str("F"),
                        ) else {
                            return Err(proptest::test_runner::TestCaseError::fail(
                                "valid fan ids",
                            ));
                        };
                        fan.push(PlanTask::new(rid.clone(), title.clone(), TaskStatus::Pending));
                        fan.push(
                            PlanTask::new(c0.clone(), title.clone(), TaskStatus::Pending)
                                .with_depends_on(alloc::vec![rid.clone()]),
                        );
                        fan.push(
                            PlanTask::new(c1, title.clone(), TaskStatus::Pending)
                                .with_depends_on(alloc::vec![rid.clone(), c0]),
                        );
                        for idx in 2..=PETRI_MAX_OUTPUT_PLACES {
                            let Ok(cid) = TaskId::from_str(&format!("F-{idx:03}")) else {
                                return Err(proptest::test_runner::TestCaseError::fail(
                                    "valid fan child id",
                                ));
                            };
                            fan.push(
                                PlanTask::new(cid, title.clone(), TaskStatus::Pending)
                                    .with_depends_on(alloc::vec![rid.clone()]),
                            );
                        }
                        let g_fan = TaskGraph::try_new(fan);
                        prop_assert!(g_fan.is_ok());
                        if let Ok(g_fan) = g_fan {
                            prop_assert_eq!(g_fan.compiled_budget(), None);
                        }
                    }
                    1 => {
                        // roots == 65 with SINK consuming RO-000 and RO-001 keeps leaves == 64.
                        let mut roots_over = Vec::with_capacity(PETRI_MAX_OUTPUT_PLACES + 2);
                        let (Ok(r0), Ok(r1), Ok(sink_id), Ok(title)) = (
                            TaskId::from_str("RO-000"),
                            TaskId::from_str("RO-001"),
                            TaskId::from_str("SINK"),
                            TaskTitle::from_str("RO"),
                        ) else {
                            return Err(proptest::test_runner::TestCaseError::fail(
                                "valid root ids",
                            ));
                        };
                        for idx in 0..=PETRI_MAX_OUTPUT_PLACES {
                            let Ok(id) = TaskId::from_str(&format!("RO-{idx:03}")) else {
                                return Err(proptest::test_runner::TestCaseError::fail(
                                    "valid root id",
                                ));
                            };
                            roots_over.push(PlanTask::new(id, title.clone(), TaskStatus::Pending));
                        }
                        roots_over.push(
                            PlanTask::new(sink_id, title, TaskStatus::Pending)
                                .with_depends_on(alloc::vec![r0, r1]),
                        );
                        let g_roots = TaskGraph::try_new(roots_over);
                        prop_assert!(g_roots.is_ok());
                        if let Ok(g_roots) = g_roots {
                            prop_assert_eq!(g_roots.compiled_budget(), None);
                        }
                    }
                    2 => {
                        let mut leaves_over = Vec::with_capacity(PETRI_MAX_INPUT_PORTS + 4);
                        let (Ok(r0), Ok(m1), Ok(m2), Ok(title)) = (
                            TaskId::from_str("R0"),
                            TaskId::from_str("M1"),
                            TaskId::from_str("M2"),
                            TaskTitle::from_str("L"),
                        ) else {
                            return Err(proptest::test_runner::TestCaseError::fail(
                                "valid leaf ids",
                            ));
                        };
                        leaves_over
                            .push(PlanTask::new(r0.clone(), title.clone(), TaskStatus::Pending));
                        leaves_over.push(
                            PlanTask::new(m1.clone(), title.clone(), TaskStatus::Pending)
                                .with_depends_on(alloc::vec![r0.clone()]),
                        );
                        leaves_over.push(
                            PlanTask::new(m2.clone(), title.clone(), TaskStatus::Pending)
                                .with_depends_on(alloc::vec![r0]),
                        );
                        for idx in 0..=PETRI_MAX_INPUT_PORTS {
                            let parent = if idx < 33 { m1.clone() } else { m2.clone() };
                            let Ok(lid) = TaskId::from_str(&format!("LO-{idx:03}")) else {
                                return Err(proptest::test_runner::TestCaseError::fail(
                                    "valid leaf child id",
                                ));
                            };
                            leaves_over.push(
                                PlanTask::new(lid, title.clone(), TaskStatus::Pending)
                                    .with_depends_on(alloc::vec![parent]),
                            );
                        }
                        let g_leaves = TaskGraph::try_new(leaves_over);
                        prop_assert!(g_leaves.is_ok());
                        if let Ok(g_leaves) = g_leaves {
                            prop_assert_eq!(g_leaves.compiled_budget(), None);
                        }
                    }
                    3 => {
                        let mut chain_over = Vec::with_capacity(PETRI_MAX_PLACES);
                        let mut prev: Option<TaskId> = None;
                        let Ok(title) = TaskTitle::from_str("CH") else {
                            return Err(proptest::test_runner::TestCaseError::fail("valid title"));
                        };
                        for idx in 0..PETRI_MAX_PLACES {
                            let Ok(id) = TaskId::from_str(&format!("CH-{idx:04}")) else {
                                return Err(proptest::test_runner::TestCaseError::fail(
                                    "valid chain id",
                                ));
                            };
                            let deps: Vec<TaskId> = prev.into_iter().collect();
                            chain_over.push(
                                PlanTask::new(id.clone(), title.clone(), TaskStatus::Pending)
                                    .with_depends_on(deps),
                            );
                            prev = Some(id);
                        }
                        let g_chain = TaskGraph::try_new(chain_over);
                        prop_assert!(g_chain.is_ok());
                        if let Ok(g_chain) = g_chain {
                            prop_assert_eq!(g_chain.compiled_budget(), None);
                        }
                    }
                    _ => {
                        let mut tr_over = Vec::with_capacity(PETRI_MAX_TRANSITIONS);
                        let Ok(title) = TaskTitle::from_str("T") else {
                            return Err(proptest::test_runner::TestCaseError::fail("valid title"));
                        };
                        for branch in 0..2usize {
                            let mut prev: Option<TaskId> = None;
                            for idx in 0..512usize {
                                let Ok(id) = TaskId::from_str(&format!("T{branch}-{idx:03}"))
                                else {
                                    return Err(proptest::test_runner::TestCaseError::fail(
                                        "valid branch id",
                                    ));
                                };
                                let deps: Vec<TaskId> = prev.into_iter().collect();
                                tr_over.push(
                                    PlanTask::new(id.clone(), title.clone(), TaskStatus::Pending)
                                        .with_depends_on(deps),
                                );
                                prev = Some(id);
                            }
                        }
                        let g_tr = TaskGraph::try_new(tr_over);
                        prop_assert!(g_tr.is_ok());
                        if let Ok(g_tr) = g_tr {
                            prop_assert_eq!(g_tr.compiled_budget(), None);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(feature = "proptest")]
mod arb_task_status {
    use super::*;

    proptest! {
        #[test]
        fn produces_valid_parseable_status_variants(
            status in symbiote_plan::arb_task_status(),
        ) {
            prop_assert_eq!(TaskStatus::from_str(status.as_str()), Ok(status));
        }
    }
}

#[cfg(feature = "proptest")]
mod arb_plan_filter {
    use super::*;

    proptest! {
        #[test]
        fn produces_valid_parseable_filter_variants(
            filter in symbiote_plan::arb_plan_filter(),
        ) {
            prop_assert_eq!(PlanFilter::from_str(filter.as_str()), Ok(filter));
        }
    }
}

#[cfg(feature = "proptest")]
mod arb_task_graph {
    use super::*;

    proptest! {
        #[test]
        fn always_satisfies_filter_monotonicity_and_topological_order(
            graph in symbiote_plan::arb_task_graph(12),
            filter in symbiote_plan::arb_plan_filter(),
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
    }
}
