use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use core::str::FromStr;

use proptest::prelude::*;
use symbiote_petri::{ColoredToken, GuardTag, PortKind, TransitionBody};

use symbiote_plan::{
    PlanFilter, PlanTask, TaskGraph, TaskId, TaskStatus, TaskTitle, classify_dependency_ports,
};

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
                        let decoded = serde_json::from_str::<symbiote_plan::TaskBinding>(&json).ok();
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

        use symbiote_plan::{
            BoundTask, FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID, PlanTask,
            TaskBindingError, TaskId, TaskStatus, TaskTitle,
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

mod task_graph {
    mod compile_with_gate_loop {
        use alloc::format;
        use alloc::vec::Vec;
        use core::str::FromStr;

        use proptest::prelude::*;
        use symbiote_petri::ColoredToken;

        use symbiote_plan::{
            CAP_PLAN_FORK, CAP_PLAN_JOIN, GATE_FAIL_GUARD, GATE_PASS_GUARD, MaxTaskTries,
            PlanFilter, PlanTask, TaskAssignee, TaskBranch, TaskDescription, TaskGraph, TaskId,
            TaskStatus, TaskTitle, TaskTryNumber, TaskWorktreePath, WORK_DONE_GUARD,
        };

        fn rich_acyclic_dag(max_tasks: usize) -> impl Strategy<Value = Option<TaskGraph>> {
            (1usize..=max_tasks).prop_flat_map(|n| {
                let edge_slots = n.saturating_mul(n.saturating_sub(1)) / 2;
                (
                    prop::collection::vec(0usize..4, n),
                    prop::collection::vec(any::<bool>(), edge_slots),
                    prop::collection::vec(0u8..16, n),
                    any::<bool>(),
                )
                    .prop_map(
                        move |(status_idxs, edge_mask, meta_flags, reverse_input)| {
                            let status_table = [
                                TaskStatus::Pending,
                                TaskStatus::Active,
                                TaskStatus::Completed,
                                TaskStatus::Error,
                            ];
                            let mut tasks = Vec::with_capacity(n);
                            let mut edges = edge_mask.into_iter();
                            for i in 0..n {
                                let mut deps = Vec::new();
                                for j in 0..i {
                                    if edges.next() == Some(true) {
                                        deps.push(TaskId::from_str(&format!("T-{j:02}")).ok()?);
                                    }
                                }
                                let tid = TaskId::from_str(&format!("T-{i:02}")).ok()?;
                                let title = TaskTitle::from_str(&format!("Task {i}")).ok()?;
                                let mut task =
                                    PlanTask::new(tid, title, status_table[status_idxs[i]])
                                        .with_depends_on(deps);
                                let flag = meta_flags[i];
                                if flag & 1 != 0 {
                                    task = task.with_description(
                                        TaskDescription::from_str(&format!("Desc {i}")).ok()?,
                                    );
                                }
                                if flag & 2 != 0 {
                                    task = task.with_git_branch(
                                        TaskBranch::from_str(&format!("branch-{i}")).ok()?,
                                    );
                                }
                                if flag & 4 != 0 {
                                    task = task.with_git_worktree_path(
                                        TaskWorktreePath::from_str(&format!("wt/{i}")).ok()?,
                                    );
                                }
                                if flag & 8 != 0 {
                                    task = task.with_assignee(
                                        TaskAssignee::from_str(&format!("worker-{i}")).ok()?,
                                    );
                                }
                                tasks.push(task);
                            }
                            if reverse_input {
                                tasks.reverse();
                            }
                            TaskGraph::try_new(tasks).ok()
                        },
                    )
            })
        }

        fn fire_step(
            wf: &symbiote_petri::WorkflowNet<
                symbiote_kernel::CapabilityId,
                symbiote_petri::GuardTag,
            >,
            marking: &mut symbiote_petri::Marking<ColoredToken<u64, u64, symbiote_petri::GuardTag>>,
            tr_id: symbiote_petri::TransitionId,
            in_len: usize,
            next_ev: &mut u64,
            tag: symbiote_petri::GuardTag,
        ) -> Result<(), TestCaseError> {
            let out = wf.fire(
                marking,
                tr_id,
                &alloc::vec![0; in_len],
                &ColoredToken::new(*next_ev, *next_ev, tag),
            );
            prop_assert!(out.is_ok());
            if let Ok(o) = out {
                *marking = o.marking().clone();
            }
            *next_ev += 1;
            Ok(())
        }

        fn assert_slot_capabilities(
            w: &symbiote_plan::TaskBinding,
            g: &symbiote_plan::TaskBinding,
            p: &symbiote_plan::TaskBinding,
            slot: usize,
        ) -> Result<(), TestCaseError> {
            let slot_u16 = u16::try_from(slot).ok();
            prop_assert!(slot_u16.is_some());
            if let Some(slot_u16) = slot_u16 {
                prop_assert_eq!(
                    w.capability_id().as_u16(),
                    symbiote_plan::FIRST_TASK_CAPABILITY_ID + slot_u16
                );
                prop_assert_eq!(
                    g.capability_id().as_u16(),
                    symbiote_plan::FIRST_GATE_CAPABILITY_ID + slot_u16
                );
                prop_assert_eq!(
                    p.capability_id().as_u16(),
                    symbiote_plan::FIRST_GATE_PASS_CAPABILITY_ID + slot_u16
                );
            }
            Ok(())
        }

        fn fire_trials(
            compiled: &symbiote_plan::CompiledPlan,
            task_id: &TaskId,
            trials: usize,
            marking: &mut symbiote_petri::Marking<ColoredToken<u64, u64, symbiote_petri::GuardTag>>,
            next_ev: &mut u64,
        ) -> Result<(), TestCaseError> {
            let wf = compiled.workflow();
            for trial in compiled.bindings_for_task(task_id).into_iter().take(trials) {
                prop_assert_eq!(trial.kind(), symbiote_plan::PlanStepKind::GateTrial);
                prop_assert_eq!(trial.task_id(), Some(task_id));
                prop_assert_eq!(trial.attempt(), None);
                prop_assert_eq!(
                    trial.capability_id().as_u16(),
                    4072 + trial.transition_id().as_u16()
                );
                prop_assert_eq!(trial.task(), None);
                prop_assert_eq!(trial.gate(), None);
                prop_assert_eq!(trial.gate_pass(), None);
                prop_assert_eq!(trial.title(), None);
                prop_assert_eq!(trial.description(), None);
                prop_assert_eq!(trial.status(), None);
                prop_assert!(trial.depends_on().is_empty());
                prop_assert_eq!(trial.git_branch(), None);
                prop_assert_eq!(trial.git_worktree_path(), None);
                prop_assert_eq!(trial.assignee(), None);
                #[cfg(feature = "serde")]
                {
                    let wire = serde_json::to_string(trial)?;
                    let decoded = serde_json::from_str::<symbiote_plan::TaskBinding>(&wire)?;
                    prop_assert_eq!(&decoded, trial);
                    let mut raw: serde_json::Value = serde_json::from_str(&wire)?;
                    raw["capability_id"] = 1.into();
                    prop_assert!(
                        serde_json::from_str::<symbiote_plan::TaskBinding>(&raw.to_string())
                            .is_err()
                    );
                }
                let tr = wf
                    .net()
                    .transition(trial.transition_id())
                    .ok_or_else(|| TestCaseError::fail("trial"))?;
                fire_step(wf, marking, tr.id(), tr.inputs().len(), next_ev, GATE_FAIL_GUARD)?;
            }

            Ok(())
        }

        fn check_gate_loop_dag(
            graph: &TaskGraph,
            max_tries_raw: u8,
            pass_on_raw: u8,
            trials: usize,
        ) -> Result<(), TestCaseError> {
            let Some(max_tries) = MaxTaskTries::try_from_u8(max_tries_raw) else {
                return Err(TestCaseError::fail("valid max_tries"));
            };
            let Ok(compiled) =
                graph.compile_with_gate_trials(PlanFilter::All, max_tries, |_| trials)
            else {
                return Err(TestCaseError::fail("valid gate loop compile"));
            };
            let k = max_tries.as_usize();
            let expected_transitions = (3 * k + trials) * graph.len()
                + usize::from(compiled.has_plan_fork())
                + usize::from(compiled.has_plan_join());
            prop_assert_eq!(compiled.workflow().net().transitions().len(), expected_transitions);
            prop_assert_eq!(compiled.bindings().len(), expected_transitions);

            let pass_try = pass_on_raw.min(max_tries_raw);
            let wf = compiled.workflow();
            let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, WORK_DONE_GUARD));
            let mut next_ev = 2u64;

            if compiled.has_plan_fork()
                && let Some(fork) = compiled.binding(CAP_PLAN_FORK)
            {
                fire_step(
                    wf,
                    &mut marking,
                    fork.transition_id(),
                    1,
                    &mut next_ev,
                    WORK_DONE_GUARD,
                )?;
            }

            for (task_idx, task_id) in compiled.task_order().iter().enumerate() {
                fire_trials(&compiled, task_id, trials, &mut marking, &mut next_ev)?;
                for try_idx in 0..k {
                    let try_num = u8::try_from(try_idx + 1).ok();
                    let Some(tn) = try_num.and_then(TaskTryNumber::try_from_u8) else {
                        return Err(TestCaseError::fail("valid try_num"));
                    };
                    let (Some(w), Some(g), Some(p)) = (
                        compiled.work_binding_for_task(task_id, tn),
                        compiled.gate_binding_for_task(task_id, tn),
                        compiled.gate_pass_binding_for_task(task_id, tn),
                    ) else {
                        return Err(TestCaseError::fail("missing task try bindings"));
                    };
                    assert_slot_capabilities(w, g, p, task_idx * k + try_idx)?;
                    if try_num.is_some_and(|n| n <= pass_try) {
                        let in_len =
                            wf.net().transition(w.transition_id()).map_or(1, |t| t.inputs().len());
                        fire_step(
                            wf,
                            &mut marking,
                            w.transition_id(),
                            in_len,
                            &mut next_ev,
                            WORK_DONE_GUARD,
                        )?;
                        let gate_tag = if try_num == Some(pass_try) {
                            GATE_PASS_GUARD
                        } else {
                            GATE_FAIL_GUARD
                        };
                        fire_step(wf, &mut marking, g.transition_id(), 1, &mut next_ev, gate_tag)?;
                    }
                }
                if let Some(tn) = TaskTryNumber::try_from_u8(pass_try)
                    && let Some(p) = compiled.gate_pass_binding_for_task(task_id, tn)
                {
                    fire_step(
                        wf,
                        &mut marking,
                        p.transition_id(),
                        1,
                        &mut next_ev,
                        GATE_PASS_GUARD,
                    )?;
                }
            }

            if compiled.has_plan_join()
                && let Some(join) = compiled.binding(CAP_PLAN_JOIN)
            {
                fire_step(
                    wf,
                    &mut marking,
                    join.transition_id(),
                    join.depends_on().len(),
                    &mut next_ev,
                    GATE_PASS_GUARD,
                )?;
            }

            prop_assert_eq!(marking.count_at(wf.exit()), 1);
            Ok(())
        }

        proptest! {
            #[test]
            fn any_small_acyclic_dag_compiles_as_bounded_gate_loop_and_reaches_exit(
                graph in rich_acyclic_dag(6),
                trials in 0usize..=16,
                max_tries_raw in 1u8..=4u8,
                pass_on_raw in 1u8..=4u8,
            ) {
                prop_assert!(graph.is_some(), "valid-by-construction DAG must succeed");
                if let Some(graph) = graph {
                    check_gate_loop_dag(&graph, max_tries_raw, pass_on_raw, trials)?;
                }
            }

            #[cfg(feature = "proptest")]
            #[test]
            fn arb_task_graph_compiles_as_bounded_gate_loop_and_reaches_exit(
                graph in symbiote_plan::arb_task_graph(6),
                max_tries_raw in 1u8..=4u8,
                pass_on_raw in 1u8..=4u8,
            ) {
                check_gate_loop_dag(&graph, max_tries_raw, pass_on_raw, 0)?;
            }
        }
    }
}

mod binding_and_compile_error_laws {
    use alloc::format;
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::str::FromStr;

    use proptest::prelude::*;
    use symbiote_kernel::CapabilityId;
    use symbiote_petri::{MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, TransitionId};

    use symbiote_plan::{
        BoundGate, BoundGatePass, BoundTask, CAP_PLAN_FORK, CAP_PLAN_JOIN, CompileError,
        FIRST_GATE_CAPABILITY_ID, FIRST_GATE_PASS_CAPABILITY_ID, FIRST_TASK_CAPABILITY_ID,
        JoinedLeaves, LAST_GATE_CAPABILITY_ID, LAST_GATE_PASS_CAPABILITY_ID, MAX_DEPENDS_PER_TASK,
        MaxTaskTries, PlanFilter, PlanStepKind, PlanTask, TaskAssignee, TaskAttempt, TaskBinding,
        TaskBindingBody, TaskBindingError, TaskBranch, TaskDescription, TaskGraph, TaskId,
        TaskStatus, TaskTitle, TaskTryNumber, TaskWorktreePath,
    };

    proptest! {
        #[test]
        fn bound_roles_accessors_serde_and_error_laws_hold(
            gate_cap_raw in prop_oneof![
                1u16..FIRST_GATE_CAPABILITY_ID,
                FIRST_GATE_CAPABILITY_ID..=LAST_GATE_CAPABILITY_ID,
                (LAST_GATE_CAPABILITY_ID + 1)..=(LAST_GATE_CAPABILITY_ID + 32),
            ],
            pass_cap_raw in prop_oneof![
                1u16..FIRST_GATE_PASS_CAPABILITY_ID,
                FIRST_GATE_PASS_CAPABILITY_ID..=LAST_GATE_PASS_CAPABILITY_ID,
                (LAST_GATE_PASS_CAPABILITY_ID + 1)..=(LAST_GATE_PASS_CAPABILITY_ID + 32),
            ],
            leaf_count in 0usize..=4,
        ) {
            let checked = (|| -> Option<()> {
                let t1 = TransitionId::const_new::<1>();
                let tid = TaskId::from_str("T-1").ok()?;
                let tid2 = TaskId::from_str("T-2").ok()?;
                let title = TaskTitle::from_str("Main").ok()?;
                let desc = TaskDescription::from_str("Desc").ok()?;
                let branch = TaskBranch::from_str("dkubb/add/t1").ok()?;
                let wt = TaskWorktreePath::from_str("/tmp/wt").ok()?;
                let who = TaskAssignee::from_str("agent").ok()?;
                let att = TaskAttempt::try_new(TaskTryNumber::FIRST, MaxTaskTries::DEFAULT).ok()?;

                // BoundGate range invariant.
                let g_cap = CapabilityId::try_from_u16(gate_cap_raw)?;
                let g_res = BoundGate::try_new(g_cap, tid.clone(), att);
                let g_in_range = (FIRST_GATE_CAPABILITY_ID..=LAST_GATE_CAPABILITY_ID).contains(&gate_cap_raw);
                assert_eq!(g_res.is_ok(), g_in_range);
                if let Err(err) = g_res {
                    assert_eq!(err, TaskBindingError::GateCapabilityOutOfRange(g_cap));
                }

                // BoundGatePass range invariant.
                let p_cap = CapabilityId::try_from_u16(pass_cap_raw)?;
                let p_res = BoundGatePass::try_new(p_cap, tid.clone(), att);
                let p_in_range = (FIRST_GATE_PASS_CAPABILITY_ID..=LAST_GATE_PASS_CAPABILITY_ID).contains(&pass_cap_raw);
                assert_eq!(p_res.is_ok(), p_in_range);
                if let Err(err) = p_res {
                    assert_eq!(err, TaskBindingError::GatePassCapabilityOutOfRange(p_cap));
                }

                // JoinedLeaves validation + Deref.
                let mut leaves_vec = Vec::with_capacity(leaf_count);
                for i in 0..leaf_count {
                    leaves_vec.push(TaskId::from_str(&format!("L-{i}")).ok()?);
                }
                let jl_res = JoinedLeaves::try_new(leaves_vec);
                assert_eq!(jl_res.is_ok(), leaf_count >= 2);
                if let Ok(jl) = jl_res {
                    assert_eq!(&*jl, jl.as_slice());
                }
                assert!(matches!(
                    JoinedLeaves::try_new(vec![tid.clone(), tid.clone()]),
                    Err(TaskBindingError::DuplicateDependency(_))
                ));
                let over_leaves: Vec<TaskId> = (0..=MAX_INPUT_PORTS)
                    .filter_map(|i| TaskId::from_str(&format!("OV-{i}")).ok())
                    .collect();
                assert!(matches!(
                    JoinedLeaves::try_new(over_leaves),
                    Err(TaskBindingError::TooManyJoinedLeaves { .. })
                ));

                // BoundTask validation errors: TooManyDependencies, SelfDependency, DuplicateDependency.
                let task_cap = CapabilityId::try_from_u16(FIRST_TASK_CAPABILITY_ID)?;
                let over_deps: Vec<TaskId> = (0..=MAX_DEPENDS_PER_TASK)
                    .filter_map(|i| TaskId::from_str(&format!("D-{i}")).ok())
                    .collect();
                let t_over = PlanTask::new(tid.clone(), title.clone(), TaskStatus::Pending)
                    .with_depends_on(over_deps);
                assert!(matches!(
                    BoundTask::try_from_plan_task(task_cap, &t_over),
                    Err(TaskBindingError::TooManyDependencies { .. })
                ));
                let t_self = PlanTask::new(tid.clone(), title.clone(), TaskStatus::Pending)
                    .with_depends_on(vec![tid.clone()]);
                assert!(matches!(
                    BoundTask::try_from_plan_task(task_cap, &t_self),
                    Err(TaskBindingError::SelfDependency(_))
                ));
                let t_dup = PlanTask::new(tid.clone(), title.clone(), TaskStatus::Pending)
                    .with_depends_on(vec![tid2.clone(), tid2.clone()]);
                assert!(matches!(
                    BoundTask::try_from_plan_task(task_cap, &t_dup),
                    Err(TaskBindingError::DuplicateDependency(_))
                ));

                // GateTrial bindings come from the compiler and are checked in fire_trials.
                let full_plan_task = PlanTask::new(tid.clone(), title, TaskStatus::Active)
                    .with_description(desc)
                    .with_depends_on(vec![tid2.clone()])
                    .with_git_branch(branch)
                    .with_git_worktree_path(wt)
                    .with_assignee(who);
                let bt = BoundTask::try_from_plan_task(task_cap, &full_plan_task)
                    .ok()?
                    .with_attempt(att);
                let bg = BoundGate::try_new(
                    CapabilityId::try_from_u16(FIRST_GATE_CAPABILITY_ID)?,
                    tid.clone(),
                    att,
                )
                .ok()?;
                let bgp = BoundGatePass::try_new(
                    CapabilityId::try_from_u16(FIRST_GATE_PASS_CAPABILITY_ID)?,
                    tid.clone(),
                    att,
                )
                .ok()?;
                let jl_ok = JoinedLeaves::try_new(vec![tid.clone(), tid2]).ok()?;

                let b_fork = TaskBinding::plan_fork(t1);
                let b_task = TaskBinding::for_task(t1, bt);
                let b_gate = TaskBinding::for_gate(t1, bg);
                let b_pass = TaskBinding::for_gate_pass(t1, bgp);
                let b_join = TaskBinding::plan_join(t1, jl_ok);

                assert!(matches!(b_fork.body(), TaskBindingBody::PlanFork));
                assert_eq!(b_fork.kind(), PlanStepKind::PlanFork);
                assert_eq!(b_fork.capability_id(), CAP_PLAN_FORK);
                assert!(b_fork.task().is_none() && b_fork.gate().is_none() && b_fork.gate_pass().is_none());
                assert!(b_fork.attempt().is_none() && b_fork.task_id().is_none() && b_fork.title().is_none());
                assert!(b_fork.description().is_none() && b_fork.status().is_none());
                assert_eq!(b_fork.depends_on().len(), 0);
                assert!(b_fork.git_branch().is_none() && b_fork.git_worktree_path().is_none() && b_fork.assignee().is_none());

                assert_eq!(b_task.kind(), PlanStepKind::Task);
                assert!(b_task.task().is_some() && b_task.gate().is_none() && b_task.gate_pass().is_none());
                assert_eq!(b_task.task_id(), Some(&tid));
                assert_eq!(b_task.attempt(), Some(att));
                assert!(b_task.title().is_some() && b_task.description().is_some());
                assert_eq!(b_task.status(), Some(TaskStatus::Active));
                assert!(b_task.git_branch().is_some() && b_task.git_worktree_path().is_some() && b_task.assignee().is_some());

                assert_eq!(b_gate.kind(), PlanStepKind::Gate);
                assert!(b_gate.task().is_none() && b_gate.gate().is_some() && b_gate.gate_pass().is_none());
                assert_eq!(b_gate.task_id(), Some(&tid));
                assert_eq!(b_gate.attempt(), Some(att));
                assert_eq!(b_gate.depends_on().len(), 0);

                assert_eq!(b_pass.kind(), PlanStepKind::GatePass);
                assert!(b_pass.task().is_none() && b_pass.gate().is_none() && b_pass.gate_pass().is_some());
                assert_eq!(b_pass.task_id(), Some(&tid));
                assert_eq!(b_pass.attempt(), Some(att));
                assert_eq!(b_pass.depends_on().len(), 0);

                assert_eq!(b_join.kind(), PlanStepKind::PlanJoin);
                assert_eq!(b_join.capability_id(), CAP_PLAN_JOIN);
                assert_eq!(b_join.depends_on().len(), 2);

                #[cfg(feature = "serde")]
                {
                    for binding in [&b_fork, &b_task, &b_gate, &b_pass, &b_join] {
                        let json = serde_json::to_string(binding).ok()?;
                        let decoded = serde_json::from_str::<TaskBinding>(&json).ok()?;
                        assert_eq!(&decoded, binding);
                    }
                    // Invalid synthetic capabilities & out-of-range gate/pass caps on Deserialize:
                    let bad_fork = "{\"kind\":\"plan_fork\",\"capability_id\":2,\"transition_id\":1}";
                    let bad_join = "{\"kind\":\"plan_join\",\"capability_id\":1,\"transition_id\":1,\"depends_on\":[\"A\",\"B\"]}";
                    let bad_join_leaves = "{\"kind\":\"plan_join\",\"capability_id\":2,\"transition_id\":1,\"depends_on\":[\"A\"]}";
                    let bad_task_cap = "{\"kind\":\"task\",\"capability_id\":1,\"transition_id\":1,\"task_id\":\"A\",\"title\":\"A\",\"status\":\"pending\"}";
                    let bad_gate = "{\"kind\":\"gate\",\"capability_id\":1,\"transition_id\":1,\"task_id\":\"A\",\"attempt\":{\"try_number\":1,\"max_tries\":1}}";
                    let bad_pass = "{\"kind\":\"gate_pass\",\"capability_id\":1,\"transition_id\":1,\"task_id\":\"A\",\"attempt\":{\"try_number\":1,\"max_tries\":1}}";
                    assert!(serde_json::from_str::<TaskBinding>("{}").is_err());
                    assert!(serde_json::from_str::<TaskBinding>(bad_fork).is_err());
                    assert!(serde_json::from_str::<TaskBinding>(bad_join).is_err());
                    assert!(serde_json::from_str::<TaskBinding>(bad_join_leaves).is_err());
                    assert!(serde_json::from_str::<TaskBinding>(bad_task_cap).is_err());
                    assert!(serde_json::from_str::<TaskBinding>(bad_gate).is_err());
                    assert!(serde_json::from_str::<TaskBinding>(bad_pass).is_err());
                }

                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn compile_error_limits_display_and_compiled_plan_accessors_hold(
            max_tries_raw in 1u8..=3,
        ) {
            let checked = (|| -> Option<()> {
                let mt = MaxTaskTries::try_from_u8(max_tries_raw)?;
                let mk = |name: &str, status: TaskStatus, deps: Vec<TaskId>| -> Option<PlanTask> {
                    Some(
                        PlanTask::new(
                            TaskId::from_str(name).ok()?,
                            TaskTitle::from_str(name).ok()?,
                            status,
                        )
                        .with_depends_on(deps),
                    )
                };

                // 1) EmptySubgraph in both Direct and GateLoop.
                let g_done = TaskGraph::try_new(vec![mk("T-1", TaskStatus::Completed, Vec::new())?]).ok()?;
                assert_eq!(
                    g_done.compile(PlanFilter::PendingOnly),
                    Err(CompileError::EmptySubgraph { filter: PlanFilter::PendingOnly })
                );
                assert_eq!(
                    g_done.compile_with_gate_loop(PlanFilter::PendingOnly, mt),
                    Err(CompileError::EmptySubgraph { filter: PlanFilter::PendingOnly })
                );

                // 2) CompiledPlan accessors (filter, bindings_for_task, binding_for_transition, gate_loop_max_tries, into_parts, serde).
                let compiled_gl = g_done.compile_with_gate_loop(PlanFilter::All, mt).ok()?;
                assert_eq!(compiled_gl.filter(), PlanFilter::All);
                assert_eq!(compiled_gl.gate_loop_max_tries(), Some(mt));
                let t1_id = TaskId::from_str("T-1").ok()?;
                assert_eq!(compiled_gl.bindings_for_task(&t1_id).len(), 3 * mt.as_usize());
                let first_tr = compiled_gl.workflow().net().transitions()[0].id();
                assert!(compiled_gl.binding_for_transition(first_tr).is_some());
                #[cfg(feature = "serde")]
                assert!(serde_json::to_string(&compiled_gl).is_ok());
                let (wf_p, binds_p) = compiled_gl.into_parts();
                assert_eq!(wf_p.net().transitions().len(), binds_p.len());

                // 3) OutputPortLimitExceeded on a single task (65 dependents) in Direct & GateLoop + Display!
                let root_id = TaskId::from_str("ROOT").ok()?;
                let mut star_tasks = vec![mk("ROOT", TaskStatus::Pending, Vec::new())?];
                for i in 0..=MAX_OUTPUT_PLACES {
                    star_tasks.push(mk(&format!("CH-{i:03}"), TaskStatus::Pending, vec![root_id.clone()])?);
                }
                let g_star = TaskGraph::try_new(star_tasks).ok()?;
                let err_star_dir = g_star.compile(PlanFilter::All).err()?;
                assert!(matches!(err_star_dir, CompileError::OutputPortLimitExceeded { task_id: Some(_), .. }));
                assert_eq!(
                    err_star_dir.to_string(),
                    format!(
                        "task `ROOT` has {} direct dependents, maximum is {}",
                        MAX_OUTPUT_PLACES + 1,
                        MAX_OUTPUT_PLACES
                    )
                );
                let err_star_gl = g_star.compile_with_gate_loop(PlanFilter::All, mt).err()?;
                assert!(matches!(err_star_gl, CompileError::OutputPortLimitExceeded { task_id: Some(_), .. }));

                // 4) OutputPortLimitExceeded on synthetic PlanFork (65 independent roots -> task_id: None) + Display!
                let mut wide_roots = Vec::with_capacity(MAX_OUTPUT_PLACES + 1);
                for i in 0..=MAX_OUTPUT_PLACES {
                    wide_roots.push(mk(&format!("R-{i:03}"), TaskStatus::Pending, Vec::new())?);
                }
                let g_wide = TaskGraph::try_new(wide_roots).ok()?;
                let expected_fork_err = CompileError::OutputPortLimitExceeded {
                    task_id: None,
                    count: MAX_OUTPUT_PLACES + 1,
                    max: MAX_OUTPUT_PLACES,
                };
                let err_fork = g_wide.compile(PlanFilter::All).err()?;
                assert_eq!(err_fork, expected_fork_err);
                assert_eq!(
                    err_fork.to_string(),
                    format!(
                        "{} tasks can start at once, maximum is {}; add a dependency",
                        MAX_OUTPUT_PLACES + 1,
                        MAX_OUTPUT_PLACES
                    )
                );
                assert_eq!(
                    g_wide.compile_with_gate_loop(PlanFilter::All, mt),
                    Err(expected_fork_err)
                );

                // 5) InputPortLimitExceeded on synthetic PlanJoin (1 root -> 2 mids -> 65 leaves, no task > 64 out!).
                let mut fan_join = vec![mk("R0", TaskStatus::Pending, Vec::new())?];
                let r0 = TaskId::from_str("R0").ok()?;
                let m1 = TaskId::from_str("M1").ok()?;
                let m2 = TaskId::from_str("M2").ok()?;
                fan_join.push(mk("M1", TaskStatus::Pending, vec![r0.clone()])?);
                fan_join.push(mk("M2", TaskStatus::Pending, vec![r0])?);
                for i in 0..=MAX_INPUT_PORTS {
                    let parent = if i < 33 { m1.clone() } else { m2.clone() };
                    fan_join.push(mk(&format!("LF-{i:03}"), TaskStatus::Pending, vec![parent])?);
                }
                let g_join = TaskGraph::try_new(fan_join).ok()?;
                let expected_join_err = CompileError::InputPortLimitExceeded {
                    count: MAX_INPUT_PORTS + 1,
                    max: MAX_INPUT_PORTS,
                };
                assert_eq!(g_join.compile(PlanFilter::All), Err(expected_join_err.clone()));
                assert_eq!(
                    g_join.compile_with_gate_loop(PlanFilter::All, mt),
                    Err(expected_join_err)
                );

                // 6) TransitionLimitExceeded & PlaceLimitExceeded via GateLoop (exact required counts).
                let mut chain_tr = Vec::with_capacity(350);
                for i in 0..350usize {
                    let deps = if i == 0 {
                        Vec::new()
                    } else {
                        vec![TaskId::from_str(&format!("C-{:03}", i - 1)).ok()?]
                    };
                    chain_tr.push(mk(&format!("C-{i:03}"), TaskStatus::Pending, deps)?);
                }
                let g_chain = TaskGraph::try_new(chain_tr).ok()?;
                assert_eq!(
                    g_chain.compile_with_gate_loop(PlanFilter::All, MaxTaskTries::DEFAULT),
                    Err(CompileError::TransitionLimitExceeded {
                        required: 3150,
                        max: symbiote_plan::PETRI_MAX_TRANSITIONS,
                    })
                );
                // PlaceLimitExceeded: dense DAG of 100 tasks where each depends on previous 11 -> 1034 edges.
                let mut dense = Vec::with_capacity(100);
                for i in 0..100usize {
                    let start = i.saturating_sub(11);
                    let mut deps = Vec::new();
                    for j in start..i {
                        deps.push(TaskId::from_str(&format!("N-{j:03}")).ok()?);
                    }
                    dense.push(mk(&format!("N-{i:03}"), TaskStatus::Pending, deps)?);
                }
                let g_dense = TaskGraph::try_new(dense).ok()?;
                assert_eq!(
                    g_dense.compile(PlanFilter::All),
                    Err(CompileError::PlaceLimitExceeded {
                        required: 1036,
                        max: symbiote_plan::PETRI_MAX_PLACES,
                    })
                );
                assert_eq!(
                    g_dense.compile_with_gate_loop(PlanFilter::All, MaxTaskTries::ONE),
                    Err(CompileError::PlaceLimitExceeded {
                        required: 1236,
                        max: symbiote_plan::PETRI_MAX_PLACES,
                    })
                );

                Some(())
            })();
            prop_assert_eq!(checked, Some(()));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn port_limit_order_and_boundaries_hold_across_compile_modes(
            roots in prop_oneof![Just(1usize), Just(MAX_OUTPUT_PLACES), (MAX_OUTPUT_PLACES + 1)..=(MAX_OUTPUT_PLACES + 2)],
            fanout in prop_oneof![Just(0usize), Just(MAX_OUTPUT_PLACES), (MAX_OUTPUT_PLACES + 1)..=(MAX_OUTPUT_PLACES + 2)],
            use_second_root in any::<bool>(),
            trials in 0usize..=1,
        ) {
            let mut tasks = Vec::with_capacity(roots + fanout);
            let owner_idx = usize::from(use_second_root && roots > 1);
            let owner_name = format!("R-{owner_idx:03}");
            let owner = TaskId::from_str(&owner_name);
            prop_assert!(owner.is_ok());
            let Ok(owner) = owner else {
                return Ok(());
            };
            for i in 0..roots {
                let tid = TaskId::from_str(&format!("R-{i:03}"));
                let title = TaskTitle::from_str(&format!("Root {i}"));
                prop_assert!(tid.is_ok() && title.is_ok());
                if let (Ok(tid), Ok(title)) = (tid, title) {
                    tasks.push(PlanTask::new(tid, title, TaskStatus::Pending));
                }
            }
            for i in 0..fanout {
                let tid = TaskId::from_str(&format!("L-{i:03}"));
                let title = TaskTitle::from_str(&format!("Leaf {i}"));
                prop_assert!(tid.is_ok() && title.is_ok());
                if let (Ok(tid), Ok(title)) = (tid, title) {
                    tasks.push(
                        PlanTask::new(tid, title, TaskStatus::Pending)
                            .with_depends_on(vec![owner.clone()]),
                    );
                }
            }

            let graph = TaskGraph::try_new(tasks);
            prop_assert!(graph.is_ok());
            let Ok(graph) = graph else {
                return Ok(());
            };

            let leaves = if fanout == 0 { roots } else { (roots - 1) + fanout };
            let one_try = MaxTaskTries::ONE;
            let direct = graph.compile_with_mode(PlanFilter::All, symbiote_plan::CompileMode::Direct);
            let gate_loop = graph.compile_with_mode(
                PlanFilter::All,
                symbiote_plan::CompileMode::GateLoop(one_try),
            );
            let gate_trials = graph.compile_with_gate_trials(PlanFilter::All, one_try, |_| trials);

            if roots > MAX_OUTPUT_PLACES {
                let expected = CompileError::OutputPortLimitExceeded {
                    task_id: None,
                    count: roots,
                    max: MAX_OUTPUT_PLACES,
                };
                prop_assert_eq!(direct.as_ref().err(), Some(&expected));
                prop_assert_eq!(gate_loop.as_ref().err(), Some(&expected));
                prop_assert_eq!(gate_trials.as_ref().err(), Some(&expected));
                prop_assert_eq!(
                    expected.to_string(),
                    format!("{roots} tasks can start at once, maximum is {MAX_OUTPUT_PLACES}; add a dependency")
                );
            } else if fanout > MAX_OUTPUT_PLACES {
                let expected = CompileError::OutputPortLimitExceeded {
                    task_id: Some(owner),
                    count: fanout,
                    max: MAX_OUTPUT_PLACES,
                };
                prop_assert_eq!(direct.as_ref().err(), Some(&expected));
                prop_assert_eq!(gate_loop.as_ref().err(), Some(&expected));
                prop_assert_eq!(gate_trials.as_ref().err(), Some(&expected));
                prop_assert_eq!(
                    expected.to_string(),
                    format!("task `{owner_name}` has {fanout} direct dependents, maximum is {MAX_OUTPUT_PLACES}")
                );
            } else if leaves > MAX_INPUT_PORTS {
                let expected = CompileError::InputPortLimitExceeded {
                    count: leaves,
                    max: MAX_INPUT_PORTS,
                };
                prop_assert_eq!(direct.as_ref().err(), Some(&expected));
                prop_assert_eq!(gate_loop.as_ref().err(), Some(&expected));
                prop_assert_eq!(gate_trials.as_ref().err(), Some(&expected));
            } else {
                prop_assert!(direct.is_ok(), "direct compile should succeed: {direct:?}");
                prop_assert!(gate_loop.is_ok(), "gate-loop compile should succeed: {gate_loop:?}");
                prop_assert!(
                    gate_trials.is_ok(),
                    "gate-trials compile should succeed: {gate_trials:?}"
                );
            }
        }
    }
}
