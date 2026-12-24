use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use core::str::FromStr;

use proptest::prelude::*;
use symbiote_petri::{ColoredToken, GuardTag, PortKind, TransitionBody};

use crate::domain::{PlanFilter, PlanTask, TaskId, TaskStatus, TaskTitle};
use crate::graph::TaskGraph;
use crate::proofs::classify_dependency_ports;

proptest! {
    #[test]
    fn any_small_acyclic_dag_compiles_and_fires_cleanly_to_single_exit_token(
        n in 1usize..10,
        edge_mask in prop::collection::vec(any::<bool>(), 0..45),
    ) {
        let mut tasks = Vec::with_capacity(n);
        let mut bit_idx = 0usize;
        for i in 0..n {
            let mut deps = Vec::new();
            for j in 0..i {
                if bit_idx < edge_mask.len() && edge_mask[bit_idx] {
                    let dep_id = TaskId::from_str(&format!("T-{j:02}"));
                    prop_assert!(dep_id.is_ok());
                    if let Ok(dep_id) = dep_id {
                        deps.push(dep_id);
                    }
                }
                bit_idx += 1;
            }
            let tid = TaskId::from_str(&format!("T-{i:02}"));
            let title = TaskTitle::from_str(&format!("Task {i}"));
            prop_assert!(tid.is_ok());
            prop_assert!(title.is_ok());
            if let (Ok(tid), Ok(title)) = (tid, title) {
                tasks.push(PlanTask::new(tid, title, TaskStatus::Pending).with_depends_on(deps));
            }
        }
        prop_assert_eq!(tasks.len(), n);

        let graph = TaskGraph::try_new(tasks);
        prop_assert!(graph.is_ok(), "in-bounds acyclic tasks must form a valid TaskGraph: {graph:?}");
        if let Ok(graph) = graph {
            let compiled = graph.compile(PlanFilter::All);
            prop_assert!(
                compiled.is_ok(),
                "in-bounds {n}-task DAG must compile cleanly: {compiled:?}"
            );
            if let Ok(compiled) = compiled {
                let expected_bindings = n
                    + usize::from(compiled.has_plan_fork())
                    + usize::from(compiled.has_plan_join());
                prop_assert_eq!(compiled.bindings().len(), expected_bindings);

                let wf = compiled.workflow();
                prop_assert_eq!(wf.net().transitions().len(), compiled.bindings().len());
                for tr in wf.net().transitions() {
                    if let TransitionBody::Atomic(cap) = tr.body() {
                        prop_assert!(compiled.binding(*cap).is_some());
                    }
                }

                // Every task transition must keep all declared dependency edges as
                // Dependency ports while classify_dependency_ports stays consistent on the DAG.
                let mut all_edges = Vec::new();
                for (v_idx, task) in graph.tasks().iter().enumerate() {
                    for dep in task.depends_on() {
                        if let Some(u_idx) = graph.index_of(dep) {
                            all_edges.push((u_idx, v_idx));
                        }
                    }
                }
                let classified = classify_dependency_ports(graph.len(), &all_edges);
                prop_assert!(classified.is_some());
                if let Some(classified) = classified {
                    prop_assert_eq!(classified.len(), all_edges.len());
                }
                for task in graph.tasks() {
                    let binding = compiled.binding_for_task(task.id());
                    prop_assert!(binding.is_some());
                    if let Some(binding) = binding {
                        prop_assert_eq!(binding.depends_on(), task.depends_on());
                        let tr = wf.net().transition(binding.transition_id());
                        prop_assert!(tr.is_some());
                        if let Some(tr) = tr {
                            prop_assert!(
                                tr.inputs().iter().all(|p| p.kind() == PortKind::Dependency)
                            );
                            let expected_in = task.depends_on().len().max(1);
                            prop_assert_eq!(tr.inputs().len(), expected_in);
                        }
                    }
                }

                let g = GuardTag::const_new::<1>();
                let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, g));
                for (next_ev, tr) in (2u64..).zip(wf.net().transitions().iter()) {
                    let picks = vec![0usize; tr.inputs().len()];
                    let tok = ColoredToken::new(next_ev, next_ev * 10, g);
                    let fired = wf.fire(&marking, tr.id(), &picks, &tok);
                    prop_assert!(fired.is_ok());
                    if let Ok(outcome) = fired {
                        marking = outcome.marking().clone();
                    }
                }
                prop_assert_eq!(marking.count_at(wf.exit()), 1);
                let total: usize = wf.net().places().iter().map(|&p| marking.count_at(p)).sum();
                prop_assert_eq!(total, 1);

                #[cfg(feature = "serde")]
                for binding in compiled.bindings().values() {
                    let wire = serde_json::to_string(binding);
                    prop_assert!(wire.is_ok());
                    if let Ok(json) = wire {
                        let decoded = serde_json::from_str::<crate::TaskBinding>(&json).ok();
                        prop_assert_eq!(decoded.as_ref(), Some(binding));
                    }
                }
            }
        }
    }
}

mod bound_task {
    mod try_from_plan_task {
        use core::str::FromStr;

        use proptest::prelude::*;
        use symbiote_kernel::CapabilityId;

        use crate::compile::{BoundTask, TaskBindingError};
        use crate::domain::{
            FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID, PlanTask, TaskId, TaskStatus,
            TaskTitle,
        };

        proptest! {
            #[test]
            fn enforces_full_compiler_capability_range_including_1001_to_1256(
                raw_cap in prop_oneof![
                    1u16..=1000,
                    FIRST_TASK_CAPABILITY_ID..=1256,
                    FIRST_TASK_CAPABILITY_ID..=LAST_TASK_CAPABILITY_ID,
                    (LAST_TASK_CAPABILITY_ID + 1)..=(LAST_TASK_CAPABILITY_ID + 32),
                    65_000u16..=u16::MAX
                ]
            ) {
                if let (Some(cap), Ok(tid), Ok(title)) = (
                    CapabilityId::try_from_u16(raw_cap),
                    TaskId::from_str("T-1"),
                    TaskTitle::from_str("Work"),
                ) {
                    let task = PlanTask::new(tid, title, TaskStatus::Pending);
                    let res = BoundTask::try_from_plan_task(cap, &task);
                    if raw_cap < FIRST_TASK_CAPABILITY_ID {
                        prop_assert_eq!(res, Err(TaskBindingError::ReservedTaskCapability(cap)));
                    } else if raw_cap > LAST_TASK_CAPABILITY_ID {
                        prop_assert_eq!(res, Err(TaskBindingError::TaskCapabilityOutOfRange(cap)));
                    } else {
                        prop_assert!(res.is_ok_and(|b| b.capability_id() == cap));
                    }
                }
            }
        }
    }
}

mod gate_loop {
    use proptest::prelude::*;
    use symbiote_petri::ColoredToken;

    use crate::domain::{
        GATE_FAIL_GUARD, GATE_PASS_GUARD, MaxTaskTries, PlanFilter, TaskTryNumber, WORK_DONE_GUARD,
    };
    use crate::graph::arb_task_graph;

    proptest! {
        #[test]
        fn any_small_acyclic_dag_compiles_as_bounded_gate_loop_and_reaches_exit(
            graph in arb_task_graph(6),
            max_tries_raw in 1u8..=4u8,
            pass_on_raw in 1u8..=4u8,
        ) {
            if let Some(max_tries) = MaxTaskTries::try_from_u8(max_tries_raw) {
                let compiled = graph.compile_with_gate_loop(PlanFilter::All, max_tries);
                prop_assert!(compiled.is_ok());
                if let Ok(compiled) = compiled {
                    let k = max_tries.as_usize();
                    let expected_transitions = 3 * graph.len() * k
                        + usize::from(compiled.has_plan_fork())
                        + usize::from(compiled.has_plan_join());
                    prop_assert_eq!(compiled.workflow().net().transitions().len(), expected_transitions);
                    prop_assert_eq!(compiled.bindings().len(), expected_transitions);

                    let pass_try = pass_on_raw.min(max_tries_raw);
                    let wf = compiled.workflow();
                    let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, WORK_DONE_GUARD));
                    let mut next_ev = 2u64;

                    if compiled.has_plan_fork()
                        && let Some(fork) = compiled.binding(crate::domain::CAP_PLAN_FORK)
                    {
                        let out = wf.fire(
                            &marking,
                            fork.transition_id(),
                            &[0],
                            &ColoredToken::new(next_ev, next_ev, WORK_DONE_GUARD),
                        );
                        prop_assert!(out.is_ok());
                        if let Ok(o) = out {
                            marking = o.marking().clone();
                        }
                        next_ev += 1;
                    }

                    for task_id in compiled.task_order() {
                        for try_num in 1u8..=pass_try {
                            if let Some(tn) = TaskTryNumber::try_from_u8(try_num) {
                                let w = compiled.work_binding_for_task(task_id, tn);
                                let g = compiled.gate_binding_for_task(task_id, tn);
                                prop_assert!(w.is_some() && g.is_some());
                                if let (Some(w), Some(g)) = (w, g) {
                                    let w_tr = wf.net().transition(w.transition_id());
                                    let in_len = w_tr.map_or(1, |t| t.inputs().len());
                                    let out = wf.fire(
                                        &marking,
                                        w.transition_id(),
                                        &alloc::vec![0; in_len],
                                        &ColoredToken::new(next_ev, next_ev, WORK_DONE_GUARD),
                                    );
                                    prop_assert!(out.is_ok());
                                    if let Ok(o) = out {
                                        marking = o.marking().clone();
                                    }
                                    next_ev += 1;

                                    let gate_tag = if try_num == pass_try {
                                        GATE_PASS_GUARD
                                    } else {
                                        GATE_FAIL_GUARD
                                    };
                                    let out = wf.fire(
                                        &marking,
                                        g.transition_id(),
                                        &[0],
                                        &ColoredToken::new(next_ev, next_ev, gate_tag),
                                    );
                                    prop_assert!(out.is_ok());
                                    if let Ok(o) = out {
                                        marking = o.marking().clone();
                                    }
                                    next_ev += 1;
                                }
                            }
                        }
                        if let Some(tn) = TaskTryNumber::try_from_u8(pass_try)
                            && let Some(p) = compiled.gate_pass_binding_for_task(task_id, tn)
                        {
                            let out = wf.fire(
                                &marking,
                                p.transition_id(),
                                &[0],
                                &ColoredToken::new(next_ev, next_ev, GATE_PASS_GUARD),
                            );
                            prop_assert!(out.is_ok());
                            if let Ok(o) = out {
                                marking = o.marking().clone();
                            }
                            next_ev += 1;
                        }
                    }

                    if compiled.has_plan_join()
                        && let Some(join) = compiled.binding(crate::domain::CAP_PLAN_JOIN)
                    {
                        let in_len = join.depends_on().len();
                        let out = wf.fire(
                            &marking,
                            join.transition_id(),
                            &alloc::vec![0; in_len],
                            &ColoredToken::new(next_ev, next_ev, GATE_PASS_GUARD),
                        );
                        prop_assert!(out.is_ok());
                        if let Ok(o) = out {
                            marking = o.marking().clone();
                        }
                    }

                    prop_assert_eq!(marking.count_at(wf.exit()), 1);
                }
            }
        }
    }
}
