use alloc::boxed::Box;
use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::error::Error;
use core::str::FromStr;

use symbiote_kernel::CapabilityId;
use symbiote_petri::{
    ColoredToken, GuardTag, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS,
    PetriNetError, PlaceId, PortKind, TransitionBody, TransitionError, TransitionId,
    WorkflowNetError,
};

use symbiote_plan::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, CompileError, CompiledPlan, FIRST_TASK_CAPABILITY_ID, PlanFilter,
    PlanStepKind, PlanTask, TaskAssignee, TaskBranch, TaskDescription, TaskGraph, TaskId,
    TaskStatus, TaskTitle, TaskWorktreePath,
};

type TestResult = Result<(), Box<dyn Error>>;

fn id(raw: &str) -> Result<TaskId, Box<dyn Error>> {
    Ok(TaskId::from_str(raw)?)
}

fn make_task(raw_id: &str, status: TaskStatus, deps: &[&str]) -> Result<PlanTask, Box<dyn Error>> {
    let mut dep_ids = Vec::with_capacity(deps.len());
    for d in deps {
        dep_ids.push(id(d)?);
    }
    Ok(PlanTask::new(id(raw_id)?, TaskTitle::try_new(format!("Title {raw_id}"))?, status)
        .with_depends_on(dep_ids))
}

fn fire_compiled_end_to_end(compiled: &CompiledPlan) -> Result<usize, Box<dyn Error>> {
    let wf = compiled.workflow();
    let g = GuardTag::const_new::<1>();
    let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, g));
    for (next_event, tr) in (2u64..).zip(wf.net().transitions().iter()) {
        let picks = vec![0usize; tr.inputs().len()];
        let out_tok = ColoredToken::new(next_event, next_event * 10, g);
        let outcome = wf.fire(&marking, tr.id(), &picks, &out_tok)?;
        marking = outcome.marking().clone();
    }

    let mut total_tokens = 0usize;
    for &place in wf.net().places() {
        total_tokens += marking.count_at(place);
    }
    assert_eq!(total_tokens, 1);
    Ok(marking.count_at(wf.exit()))
}

mod error_display {
    use super::*;

    #[test]
    fn formats_every_compile_error_variant() -> TestResult {
        let t1 = id("T-1")?;
        let p1 = PlaceId::const_new::<1>();
        let task_out = CompileError::OutputPortLimitExceeded {
            task_id: Some(t1),
            count: 65,
            max: MAX_OUTPUT_PLACES,
        };
        let fork_out = CompileError::OutputPortLimitExceeded {
            task_id: None,
            count: 65,
            max: MAX_OUTPUT_PLACES,
        };
        assert_eq!(task_out.to_string(), "task `T-1` has 65 direct dependents, maximum is 64");
        assert_eq!(
            fork_out.to_string(),
            "65 tasks can start at once, maximum is 64; add a dependency"
        );
        let variants = [
            CompileError::EmptySubgraph { filter: PlanFilter::Runnable },
            CompileError::PlaceLimitExceeded { required: MAX_PLACES + 1, max: MAX_PLACES },
            CompileError::TransitionLimitExceeded {
                required: MAX_TRANSITIONS + 1,
                max: MAX_TRANSITIONS,
            },
            CompileError::InputPortLimitExceeded { count: 65, max: MAX_INPUT_PORTS },
            task_out,
            fork_out,
            CompileError::Transition(TransitionError::EmptyInputs),
            CompileError::PetriNet(PetriNetError::EmptyPlaces),
            CompileError::WorkflowNet(WorkflowNetError::SameEntryAndExit(p1)),
        ];
        for variant in variants {
            assert_ne!(variant.to_string(), "");
        }
        Ok(())
    }
}

mod compilation {
    use super::*;

    #[test]
    fn compiles_diamond_without_synthetic_steps_and_preserves_declared_port_order() -> TestResult {
        let rich_root =
            PlanTask::new(id("T-A")?, TaskTitle::from_str("Root A")?, TaskStatus::Pending)
                .with_description(TaskDescription::from_str("Root description")?)
                .with_git_branch(TaskBranch::from_str("dkubb/add/a")?)
                .with_git_worktree_path(TaskWorktreePath::from_str("worktrees/a")?)
                .with_assignee(TaskAssignee::from_str("worker-a")?);

        let graph = TaskGraph::try_new(vec![
            rich_root,
            make_task("T-B", TaskStatus::Pending, &["T-A"])?,
            make_task("T-C", TaskStatus::Pending, &["T-A"])?,
            // Declare T-C before T-B to prove declared depends_on order is preserved on input ports.
            make_task("T-D", TaskStatus::Pending, &["T-C", "T-B"])?,
        ])?;

        let compiled = graph.compile(PlanFilter::All)?;
        assert_eq!(compiled.filter(), PlanFilter::All);
        assert!(!compiled.has_plan_fork());
        assert!(!compiled.has_plan_join());
        assert_eq!(compiled.workflow().net().places().len(), 6);
        assert_eq!(compiled.workflow().net().transitions().len(), 4);
        assert_eq!(compiled.bindings().len(), 4);
        assert_eq!(compiled.task_order(), &[id("T-A")?, id("T-B")?, id("T-C")?, id("T-D")?]);

        let root_cap = CapabilityId::try_from_u16(FIRST_TASK_CAPABILITY_ID).ok_or("invalid cap")?;
        let root_binding = compiled.binding(root_cap).ok_or("missing root binding")?;
        assert_eq!(root_binding.capability_id(), root_cap);
        assert_eq!(root_binding.transition_id(), TransitionId::const_new::<1>());
        assert_eq!(root_binding.kind(), PlanStepKind::Task);
        assert_eq!(root_binding.task_id(), Some(&id("T-A")?));
        assert_eq!(root_binding.title().map(TaskTitle::as_str), Some("Root A"));
        assert_eq!(
            root_binding.description().map(TaskDescription::as_str),
            Some("Root description")
        );
        assert_eq!(root_binding.status(), Some(TaskStatus::Pending));
        assert_eq!(root_binding.depends_on(), &[]);
        assert_eq!(root_binding.git_branch().map(TaskBranch::as_str), Some("dkubb/add/a"));
        assert_eq!(
            root_binding.git_worktree_path().map(TaskWorktreePath::as_str),
            Some("worktrees/a")
        );
        assert_eq!(root_binding.assignee().map(TaskAssignee::as_str), Some("worker-a"));

        let join_binding = compiled.binding_for_task(&id("T-D")?).ok_or("missing T-D")?;
        assert_eq!(join_binding.depends_on(), &[id("T-C")?, id("T-B")?]);
        let join_tr = compiled
            .workflow()
            .net()
            .transition(join_binding.transition_id())
            .ok_or("missing T-D transition")?;
        assert_eq!(join_tr.inputs().len(), 2);
        assert!(join_tr.inputs().iter().all(|p| p.kind() == PortKind::Dependency));

        // Confirm input[0] comes from T-C and input[1] comes from T-B.
        let right_binding = compiled.binding_for_task(&id("T-C")?).ok_or("missing T-C")?;
        let left_binding = compiled.binding_for_task(&id("T-B")?).ok_or("missing T-B")?;
        let right_out = compiled
            .workflow()
            .net()
            .transition(right_binding.transition_id())
            .ok_or("missing T-C tr")?
            .outputs()[0];
        let left_out = compiled
            .workflow()
            .net()
            .transition(left_binding.transition_id())
            .ok_or("missing T-B tr")?
            .outputs()[0];
        assert_eq!(join_tr.inputs()[0].place(), right_out);
        assert_eq!(join_tr.inputs()[1].place(), left_out);

        assert_eq!(
            compiled.binding_for_transition(TransitionId::const_new::<1>()),
            Some(root_binding)
        );
        assert_eq!(fire_compiled_end_to_end(&compiled)?, 1);

        #[cfg(feature = "serde")]
        {
            let encoded = serde_json::to_string(&compiled)?;
            assert!(encoded.contains("Root A"));
            let binding_json = serde_json::to_string(root_binding)?;
            assert_eq!(
                serde_json::from_str::<symbiote_plan::TaskBinding>(&binding_json)?,
                root_binding.clone()
            );
        }

        let (wf, map) = compiled.into_parts();
        assert_eq!(wf.net().transitions().len(), map.len());
        Ok(())
    }

    #[test]
    fn compiles_multi_root_multi_leaf_with_plan_fork_and_plan_join() -> TestResult {
        let graph = TaskGraph::try_new(vec![
            make_task("T-R1", TaskStatus::Pending, &[])?,
            make_task("T-R2", TaskStatus::Pending, &[])?,
            make_task("T-L1", TaskStatus::Pending, &["T-R1"])?,
            make_task("T-L2", TaskStatus::Pending, &["T-R1", "T-R2"])?,
        ])?;
        let compiled = graph.compile(PlanFilter::All)?;
        assert!(compiled.has_plan_fork());
        assert!(compiled.has_plan_join());
        // 2 endpoints + 2 fork places + 3 internal edges + 2 join places = 9 places; 4 + 2 = 6 transitions.
        assert_eq!(compiled.workflow().net().places().len(), 9);
        assert_eq!(compiled.workflow().net().transitions().len(), 6);
        assert_eq!(compiled.bindings().len(), 6);

        let fork = compiled.binding(CAP_PLAN_FORK).ok_or("missing fork")?;
        assert_eq!(fork.kind(), PlanStepKind::PlanFork);
        assert_eq!(fork.task_id(), None);
        assert_eq!(fork.title(), None);
        assert_eq!(fork.status(), None);
        assert_eq!(fork.attempt(), None);

        let join = compiled.binding(CAP_PLAN_JOIN).ok_or("missing join")?;
        assert_eq!(join.kind(), PlanStepKind::PlanJoin);
        assert_eq!(join.task_id(), None);
        assert_eq!(join.title(), None);
        assert_eq!(join.attempt(), None);
        assert_eq!(join.depends_on(), &[id("T-L1")?, id("T-L2")?]);

        for tr in compiled.workflow().net().transitions() {
            if let TransitionBody::Atomic(cap) = tr.body() {
                let b = compiled.binding(*cap).ok_or("unbound capability")?;
                assert_eq!(b.transition_id(), tr.id());
            }
        }

        assert_eq!(fire_compiled_end_to_end(&compiled)?, 1);
        Ok(())
    }

    #[test]
    fn rejects_empty_subgraph_and_capacity_overflows() -> TestResult {
        let done_only = TaskGraph::try_new(vec![make_task("T-1", TaskStatus::Completed, &[])?])?;
        assert_eq!(
            done_only.compile(PlanFilter::Runnable),
            Err(CompileError::EmptySubgraph { filter: PlanFilter::Runnable })
        );

        // > 64 roots overflows PlanFork output places.
        let mut many_roots = Vec::new();
        for i in 0..=MAX_OUTPUT_PLACES {
            many_roots.push(make_task(&format!("R-{i:03}"), TaskStatus::Pending, &[])?);
        }
        let g_roots = TaskGraph::try_new(many_roots)?;
        assert_eq!(
            g_roots.compile(PlanFilter::All),
            Err(CompileError::OutputPortLimitExceeded {
                task_id: None,
                count: MAX_OUTPUT_PLACES + 1,
                max: MAX_OUTPUT_PLACES,
            })
        );

        // Single root fanning out to 65 leaves overflows task output places.
        let mut fanout = vec![make_task("A-ROOT", TaskStatus::Pending, &[])?];
        for i in 0..=MAX_OUTPUT_PLACES {
            fanout.push(make_task(&format!("L-{i:03}"), TaskStatus::Pending, &["A-ROOT"])?);
        }
        let g_fanout = TaskGraph::try_new(fanout)?;
        assert_eq!(
            g_fanout.compile(PlanFilter::All),
            Err(CompileError::OutputPortLimitExceeded {
                task_id: Some(id("A-ROOT")?),
                count: MAX_OUTPUT_PLACES + 1,
                max: MAX_OUTPUT_PLACES,
            })
        );

        // 1 root -> 2 mid -> 65 leaves (33 from M1, 32 from M2) overflows PlanJoin input ports.
        let mut many_leaves = vec![
            make_task("A-ROOT", TaskStatus::Pending, &[])?,
            make_task("M-1", TaskStatus::Pending, &["A-ROOT"])?,
            make_task("M-2", TaskStatus::Pending, &["A-ROOT"])?,
        ];
        for i in 0..33 {
            many_leaves.push(make_task(&format!("L1-{i:02}"), TaskStatus::Pending, &["M-1"])?);
        }
        for i in 0..32 {
            many_leaves.push(make_task(&format!("L2-{i:02}"), TaskStatus::Pending, &["M-2"])?);
        }
        let g_leaves = TaskGraph::try_new(many_leaves)?;
        assert_eq!(
            g_leaves.compile(PlanFilter::All),
            Err(CompileError::InputPortLimitExceeded {
                count: MAX_INPUT_PORTS + 1,
                max: MAX_INPUT_PORTS,
            })
        );

        // (MAX_TRANSITIONS - 1) tasks split across two roots and two leaves add synthetic
        // PlanFork + PlanJoin -> MAX_TRANSITIONS + 1 transitions (overflows MAX_TRANSITIONS).
        let half = MAX_TRANSITIONS / 2;
        let mut split_chains = vec![
            make_task("A-000", TaskStatus::Pending, &[])?,
            make_task("B-000", TaskStatus::Pending, &[])?,
        ];
        for i in 1..half {
            let prev = format!("A-{:03}", i - 1);
            split_chains.push(make_task(&format!("A-{i:03}"), TaskStatus::Pending, &[&prev])?);
        }
        for i in 1..(MAX_TRANSITIONS - 1 - half) {
            let prev = format!("B-{:03}", i - 1);
            split_chains.push(make_task(&format!("B-{i:03}"), TaskStatus::Pending, &[&prev])?);
        }
        let g_chain = TaskGraph::try_new(split_chains)?;
        assert_eq!(
            g_chain.compile(PlanFilter::All),
            Err(CompileError::TransitionLimitExceeded {
                required: MAX_TRANSITIONS + 1,
                max: MAX_TRANSITIONS,
            })
        );

        // MAX_PLACES-node linear chain has MAX_PLACES transitions (ok) but MAX_PLACES + 1 places.
        let mut linear_chain = vec![make_task("N-000", TaskStatus::Pending, &[])?];
        for i in 1..MAX_PLACES {
            let prev = format!("N-{:03}", i - 1);
            linear_chain.push(make_task(&format!("N-{i:03}"), TaskStatus::Pending, &[&prev])?);
        }
        let g_linear = TaskGraph::try_new(linear_chain)?;
        assert_eq!(
            g_linear.compile(PlanFilter::All),
            Err(CompileError::PlaceLimitExceeded { required: MAX_PLACES + 1, max: MAX_PLACES })
        );
        Ok(())
    }

    #[test]
    fn enforces_port_limit_order_and_exact_boundaries_across_all_modes() -> TestResult {
        use symbiote_plan::{CompileMode, MaxTaskTries};

        let one_try = MaxTaskTries::ONE;

        // Exact 64-root PlanFork boundary succeeds in Direct, GateLoop, and gate-trials modes.
        let mut exact_roots = Vec::with_capacity(MAX_OUTPUT_PLACES);
        for i in 0..MAX_OUTPUT_PLACES {
            exact_roots.push(make_task(&format!("R-{i:03}"), TaskStatus::Pending, &[])?);
        }
        let g_exact_roots = TaskGraph::try_new(exact_roots)?;
        assert!(g_exact_roots.compile_with_mode(PlanFilter::All, CompileMode::Direct).is_ok());
        assert!(
            g_exact_roots
                .compile_with_mode(PlanFilter::All, CompileMode::GateLoop(one_try))
                .is_ok()
        );
        assert!(g_exact_roots.compile_with_gate_trials(PlanFilter::All, one_try, |_| 1).is_ok());

        // Exact 64-dependent task boundary succeeds in Direct, GateLoop, and gate-trials modes.
        let mut exact_fanout = vec![make_task("A-ROOT", TaskStatus::Pending, &[])?];
        for i in 0..MAX_OUTPUT_PLACES {
            exact_fanout.push(make_task(&format!("L-{i:03}"), TaskStatus::Pending, &["A-ROOT"])?);
        }
        let g_exact_fanout = TaskGraph::try_new(exact_fanout)?;
        assert!(g_exact_fanout.compile_with_mode(PlanFilter::All, CompileMode::Direct).is_ok());
        assert!(
            g_exact_fanout
                .compile_with_mode(PlanFilter::All, CompileMode::GateLoop(one_try))
                .is_ok()
        );
        assert!(g_exact_fanout.compile_with_gate_trials(PlanFilter::All, one_try, |_| 1).is_ok());

        // Simultaneous PlanFork (65 roots) + task R-000 (65 dependents) + PlanJoin (>64 leaves)
        // must report PlanFork first in every compilation mode.
        let mut fork_and_task = Vec::new();
        for i in 0..=MAX_OUTPUT_PLACES {
            fork_and_task.push(make_task(&format!("R-{i:03}"), TaskStatus::Pending, &[])?);
            fork_and_task.push(make_task(&format!("L-{i:03}"), TaskStatus::Pending, &["R-000"])?);
        }
        let g_fork_and_task = TaskGraph::try_new(fork_and_task)?;
        let expected_fork = Err(CompileError::OutputPortLimitExceeded {
            task_id: None,
            count: MAX_OUTPUT_PLACES + 1,
            max: MAX_OUTPUT_PLACES,
        });
        assert_eq!(
            g_fork_and_task.compile_with_mode(PlanFilter::All, CompileMode::Direct),
            expected_fork
        );
        assert_eq!(
            g_fork_and_task.compile_with_mode(PlanFilter::All, CompileMode::GateLoop(one_try)),
            expected_fork
        );
        assert_eq!(
            g_fork_and_task.compile_with_gate_trials(PlanFilter::All, one_try, |_| 1),
            expected_fork
        );

        // Two overflowing tasks where the lexically earlier and earlier-declared task `T-A`
        // (66 dependents) depends on the lexically later and later-declared task `T-Z`
        // (65 dependents: `T-A` plus 64 leaves). Topological order must pick `T-Z` before
        // `T-A` and before `PlanJoin` (130 leaves).
        let mut multi_task_overflow = vec![
            make_task("T-A", TaskStatus::Pending, &["T-Z"])?,
            make_task("T-Z", TaskStatus::Pending, &[])?,
        ];
        for i in 0..MAX_OUTPUT_PLACES {
            multi_task_overflow.push(make_task(
                &format!("LZ-{i:03}"),
                TaskStatus::Pending,
                &["T-Z"],
            )?);
        }
        for i in 0..=(MAX_OUTPUT_PLACES + 1) {
            multi_task_overflow.push(make_task(
                &format!("LA-{i:03}"),
                TaskStatus::Pending,
                &["T-A"],
            )?);
        }
        let g_multi = TaskGraph::try_new(multi_task_overflow)?;
        assert!(g_multi.index_of(&id("T-Z")?) < g_multi.index_of(&id("T-A")?));
        let expected_first_task = Err(CompileError::OutputPortLimitExceeded {
            task_id: Some(id("T-Z")?),
            count: MAX_OUTPUT_PLACES + 1,
            max: MAX_OUTPUT_PLACES,
        });
        assert_eq!(
            g_multi.compile_with_mode(PlanFilter::All, CompileMode::Direct),
            expected_first_task
        );
        assert_eq!(
            g_multi.compile_with_mode(PlanFilter::All, CompileMode::GateLoop(one_try)),
            expected_first_task
        );
        assert_eq!(
            g_multi.compile_with_gate_trials(PlanFilter::All, one_try, |_| 1),
            expected_first_task
        );
        Ok(())
    }

    #[test]
    fn compiles_seven_independent_tasks_into_nine_bindings_with_fork_and_join() -> TestResult {
        let mut tasks = Vec::with_capacity(7);
        for idx in 0..7 {
            tasks.push(make_task(&format!("T-{idx:02}"), TaskStatus::Pending, &[])?);
        }
        let graph = TaskGraph::try_new(tasks)?;
        let compiled = graph.compile(PlanFilter::All)?;
        assert!(compiled.has_plan_fork());
        assert!(compiled.has_plan_join());
        assert_eq!(compiled.bindings().len(), 9);
        assert_eq!(compiled.workflow().net().transitions().len(), 9);
        assert_eq!(fire_compiled_end_to_end(&compiled)?, 1);
        Ok(())
    }

    #[test]
    fn keeps_declared_dependency_edges_as_dependency_ports_preserving_depends_on() -> TestResult {
        // T-A -> T-B -> T-D, T-A -> T-C -> T-D, plus transitive shortcut T-A -> T-D.
        let graph = TaskGraph::try_new(vec![
            make_task("T-A", TaskStatus::Pending, &[])?,
            make_task("T-B", TaskStatus::Pending, &["T-A"])?,
            make_task("T-C", TaskStatus::Pending, &["T-A"])?,
            make_task("T-D", TaskStatus::Pending, &["T-A", "T-C", "T-B"])?,
        ])?;
        let compiled = graph.compile(PlanFilter::All)?;

        let td_binding = compiled.binding_for_task(&id("T-D")?).ok_or("missing T-D")?;
        // Full declared depends_on order stays intact on TaskBinding metadata.
        assert_eq!(td_binding.depends_on(), &[id("T-A")?, id("T-C")?, id("T-B")?]);

        let td_tr = compiled
            .workflow()
            .net()
            .transition(td_binding.transition_id())
            .ok_or("missing T-D transition")?;
        let kinds: Vec<symbiote_petri::PortKind> =
            td_tr.inputs().iter().map(symbiote_petri::InputPort::kind).collect();
        assert_eq!(
            kinds,
            vec![
                symbiote_petri::PortKind::Dependency,
                symbiote_petri::PortKind::Dependency,
                symbiote_petri::PortKind::Dependency,
            ]
        );
        assert_eq!(fire_compiled_end_to_end(&compiled)?, 1);
        Ok(())
    }
}

mod task_binding {
    use super::*;
    use symbiote_plan::{
        BoundTask, JoinedLeaves, MAX_DEPENDS_PER_TASK, TaskBinding, TaskBindingBody,
        TaskBindingError,
    };

    #[test]
    fn enforces_closed_role_payloads_and_error_variants() -> TestResult {
        let t1 = id("T-1")?;
        let t2 = id("T-2")?;
        let tr1 = TransitionId::const_new::<1>();
        let tr2 = TransitionId::const_new::<2>();
        let tr3 = TransitionId::const_new::<3>();
        let cap_task = CapabilityId::const_new::<1001>();

        let fork = TaskBinding::plan_fork(tr1);
        assert_eq!(fork.body(), &TaskBindingBody::PlanFork);
        assert_eq!(fork.capability_id(), CAP_PLAN_FORK);
        assert_eq!(fork.kind(), PlanStepKind::PlanFork);
        assert_eq!(fork.task(), None);
        assert_eq!(fork.task_id(), None);
        assert_eq!(fork.title(), None);
        assert_eq!(fork.description(), None);
        assert_eq!(fork.status(), None);
        assert_eq!(fork.depends_on(), []);
        assert_eq!(fork.git_branch(), None);
        assert_eq!(fork.git_worktree_path(), None);
        assert_eq!(fork.assignee(), None);

        let leaves = JoinedLeaves::try_new(vec![t1.clone(), t2.clone()])?;
        assert_eq!(leaves.as_slice(), &[t1.clone(), t2.clone()]);
        assert_eq!(&*leaves, &[t1.clone(), t2.clone()]);
        let join = TaskBinding::plan_join(tr3, leaves);
        assert!(matches!(join.body(), TaskBindingBody::PlanJoin(_)));
        assert_eq!(join.capability_id(), CAP_PLAN_JOIN);
        assert_eq!(join.kind(), PlanStepKind::PlanJoin);
        assert_eq!(join.task(), None);
        assert_eq!(join.depends_on(), &[t1.clone(), t2.clone()]);

        let plan_task =
            PlanTask::new(t1.clone(), TaskTitle::from_str("Work")?, TaskStatus::Pending)
                .with_depends_on(vec![t2.clone()]);
        let bound = BoundTask::try_from_plan_task(cap_task, &plan_task)?;
        let task_b = TaskBinding::for_task(tr2, bound.clone());
        assert_eq!(task_b.task(), Some(&bound));
        assert_eq!(task_b.capability_id(), cap_task);
        assert_eq!(task_b.kind(), PlanStepKind::Task);
        assert_eq!(task_b.task_id(), Some(&t1));
        assert_eq!(task_b.depends_on(), core::slice::from_ref(&t2));
        Ok(())
    }

    #[test]
    fn rejects_invalid_joined_leaves_and_bound_task_inputs_with_clear_display() -> TestResult {
        let t1 = id("T-1")?;
        let t2 = id("T-2")?;
        let cap_task = CapabilityId::const_new::<1001>();

        // JoinedLeaves rejections.
        assert_eq!(
            JoinedLeaves::try_new(Vec::new()),
            Err(TaskBindingError::TooFewJoinedLeaves { count: 0 })
        );
        assert_eq!(
            JoinedLeaves::try_new(vec![t1.clone()]),
            Err(TaskBindingError::TooFewJoinedLeaves { count: 1 })
        );
        assert_eq!(
            JoinedLeaves::try_new(vec![t1.clone(), t1.clone()]),
            Err(TaskBindingError::DuplicateDependency(t1.clone()))
        );
        let mut too_many_leaves = Vec::new();
        for i in 0..=MAX_INPUT_PORTS {
            too_many_leaves.push(id(&format!("L-{i:03}"))?);
        }
        assert_eq!(
            JoinedLeaves::try_new(too_many_leaves),
            Err(TaskBindingError::TooManyJoinedLeaves {
                count: MAX_INPUT_PORTS + 1,
                max: MAX_INPUT_PORTS,
            })
        );

        // BoundTask rejections.
        let plan_task =
            PlanTask::new(t1.clone(), TaskTitle::from_str("Work")?, TaskStatus::Pending)
                .with_depends_on(vec![t2.clone()]);
        assert_eq!(
            BoundTask::try_from_plan_task(CAP_PLAN_FORK, &plan_task),
            Err(TaskBindingError::ReservedTaskCapability(CAP_PLAN_FORK))
        );
        assert_eq!(
            BoundTask::try_from_plan_task(CapabilityId::const_new::<1000>(), &plan_task),
            Err(TaskBindingError::ReservedTaskCapability(CapabilityId::const_new::<1000>()))
        );
        assert!(
            BoundTask::try_from_plan_task(CapabilityId::const_new::<2024>(), &plan_task).is_ok()
        );
        assert_eq!(
            BoundTask::try_from_plan_task(CapabilityId::const_new::<2025>(), &plan_task),
            Err(TaskBindingError::TaskCapabilityOutOfRange(CapabilityId::const_new::<2025>()))
        );
        let self_dep = PlanTask::new(t1.clone(), TaskTitle::from_str("Self")?, TaskStatus::Pending)
            .with_depends_on(vec![t1.clone()]);
        assert_eq!(
            BoundTask::try_from_plan_task(cap_task, &self_dep),
            Err(TaskBindingError::SelfDependency(t1.clone()))
        );
        let dup_dep = PlanTask::new(t1.clone(), TaskTitle::from_str("Dup")?, TaskStatus::Pending)
            .with_depends_on(vec![t2.clone(), t2.clone()]);
        assert_eq!(
            BoundTask::try_from_plan_task(cap_task, &dup_dep),
            Err(TaskBindingError::DuplicateDependency(t2.clone()))
        );
        let mut too_many_deps = Vec::new();
        for i in 0..=MAX_DEPENDS_PER_TASK {
            too_many_deps.push(id(&format!("D-{i:03}"))?);
        }
        let over_dep = PlanTask::new(t1.clone(), TaskTitle::from_str("Over")?, TaskStatus::Pending)
            .with_depends_on(too_many_deps);
        assert_eq!(
            BoundTask::try_from_plan_task(cap_task, &over_dep),
            Err(TaskBindingError::TooManyDependencies {
                task_id: t1.clone(),
                count: MAX_DEPENDS_PER_TASK + 1,
                max: MAX_DEPENDS_PER_TASK,
            })
        );

        let errs = [
            TaskBindingError::InvalidSyntheticCapability {
                kind: PlanStepKind::PlanFork,
                expected: CAP_PLAN_FORK,
                actual: CAP_PLAN_JOIN,
            },
            TaskBindingError::ReservedTaskCapability(CAP_PLAN_FORK),
            TaskBindingError::TaskCapabilityOutOfRange(CapabilityId::const_new::<2025>()),
            TaskBindingError::TooManyDependencies { task_id: t1.clone(), count: 65, max: 64 },
            TaskBindingError::SelfDependency(t1),
            TaskBindingError::DuplicateDependency(t2),
            TaskBindingError::TooFewJoinedLeaves { count: 0 },
            TaskBindingError::TooManyJoinedLeaves { count: 65, max: 64 },
        ];
        for err in errs {
            assert_ne!(err.to_string(), "");
        }

        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_round_trips_and_rejects_impossible_role_payloads() -> TestResult {
        let t1 = id("T-1")?;
        let t2 = id("T-2")?;
        let fork = TaskBinding::plan_fork(TransitionId::const_new::<1>());
        let leaves = JoinedLeaves::try_new(vec![t1.clone(), t2.clone()])?;
        let join = TaskBinding::plan_join(TransitionId::const_new::<3>(), leaves);
        let plan_task = PlanTask::new(t1, TaskTitle::from_str("Work")?, TaskStatus::Pending)
            .with_depends_on(vec![t2]);
        let bound = BoundTask::try_from_plan_task(CapabilityId::const_new::<1001>(), &plan_task)?;
        let task_b = TaskBinding::for_task(TransitionId::const_new::<2>(), bound);

        for binding in [&fork, &task_b, &join] {
            let wire = serde_json::to_string(binding)?;
            assert_eq!(serde_json::from_str::<TaskBinding>(&wire)?, *binding);
        }

        // Astra audit_planmodel.log attack witnesses must all fail closed.
        let invalid_payloads = [
            r#"{"kind":"task","capability_id":1001,"transition_id":2,"title":"A","status":"pending","depends_on":[]}"#,
            r#"{"kind":"task","capability_id":1001,"transition_id":2,"task_id":null,"title":"A","status":"pending","depends_on":[]}"#,
            r#"{"kind":"task","capability_id":1,"transition_id":1,"task_id":"T-1","title":"A","status":"pending","depends_on":[]}"#,
            r#"{"kind":"task","capability_id":1000,"transition_id":1,"task_id":"T-1","title":"A","status":"pending","depends_on":[]}"#,
            r#"{"kind":"task","capability_id":2025,"transition_id":1,"task_id":"T-1","title":"A","status":"pending","depends_on":[]}"#,
            r#"{"kind":"plan_join","capability_id":2,"transition_id":4,"depends_on":[]}"#,
            r#"{"kind":"plan_join","capability_id":2,"transition_id":4,"depends_on":["T-1"]}"#,
            r#"{"kind":"plan_join","capability_id":2,"transition_id":4,"depends_on":["T-1","T-1"]}"#,
            r#"{"kind":"plan_join","capability_id":1001,"transition_id":4,"depends_on":["T-1","T-2"]}"#,
            r#"{"kind":"plan_fork","capability_id":2,"transition_id":1}"#,
            r#"{"kind":"plan_fork","capability_id":1,"transition_id":1,"task_id":"T-1"}"#,
            r#"{"kind":"plan_fork","capability_id":1,"transition_id":1,"depends_on":[]}"#,
            r#"{"kind":"plan_join","capability_id":2,"transition_id":4,"depends_on":["T-1","T-2"],"title":"X"}"#,
            r#"{"kind":"task","capability_id":1001,"transition_id":2,"task_id":"T-1","title":"A","status":"pending","depends_on":["T-1"]}"#,
            r#"{"kind":"task","capability_id":1001,"transition_id":2,"task_id":"T-1","title":"A","status":"pending","depends_on":["T-2","T-2"]}"#,
        ];
        for payload in invalid_payloads {
            assert!(
                serde_json::from_str::<TaskBinding>(payload).is_err(),
                "expected TaskBinding serde rejection for: {payload}"
            );
        }

        let deps65: Vec<alloc::string::String> = (0..65).map(|i| format!("\"D-{i:03}\"")).collect();
        let over65 = format!(
            r#"{{"kind":"task","capability_id":1001,"transition_id":2,"task_id":"T-1","title":"A","status":"pending","depends_on":[{}]}}"#,
            deps65.join(",")
        );
        assert!(serde_json::from_str::<TaskBinding>(&over65).is_err());

        Ok(())
    }
}

mod compile_plan {
    use super::*;

    #[test]
    fn connects_ports_in_declared_order_whatever_the_task_order() -> TestResult {
        // Places follow (producer, consumer) order, whatever order the tasks are supplied in
        // and whatever order T-4 declares its inputs in.
        let mut tasks = vec![
            make_task("T-1", TaskStatus::Pending, &[])?,
            make_task("T-2", TaskStatus::Pending, &["T-1"])?,
            make_task("T-3", TaskStatus::Pending, &["T-1"])?,
            make_task("T-4", TaskStatus::Pending, &["T-3", "T-1", "T-2"])?,
        ];
        tasks.reverse();
        let graph = TaskGraph::try_new(tasks)?;
        let compiled = graph.compile(PlanFilter::All)?;
        let ports: Vec<(Vec<u16>, Vec<u16>)> = compiled
            .workflow()
            .net()
            .transitions()
            .iter()
            .map(|tr| {
                (
                    tr.inputs().iter().map(|port| port.place().as_u16()).collect(),
                    tr.outputs().iter().map(|place| place.as_u16()).collect(),
                )
            })
            .collect();
        assert_eq!(
            ports,
            vec![
                (vec![1], vec![2, 3, 4]),
                (vec![2], vec![5]),
                (vec![3], vec![6]),
                (vec![6, 4, 5], vec![7]),
            ]
        );
        Ok(())
    }
}

mod bound_task {
    mod try_from_plan_task {
        use core::str::FromStr;

        use symbiote_kernel::CapabilityId;

        use symbiote_plan::{
            BoundTask, FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID, PlanTask,
            TaskBindingError, TaskId, TaskStatus, TaskTitle,
        };

        #[test]
        fn accepts_full_1001_to_2024_range_and_rejects_reserved_or_out_of_range() {
            if let (Ok(tid), Ok(title)) = (TaskId::from_str("T-1"), TaskTitle::from_str("Work")) {
                let task = PlanTask::new(tid, title, TaskStatus::Pending);
                for raw in FIRST_TASK_CAPABILITY_ID..=LAST_TASK_CAPABILITY_ID {
                    if let Some(cap) = CapabilityId::try_from_u16(raw) {
                        assert!(BoundTask::try_from_plan_task(cap, &task).is_ok());
                    }
                }
                for reserved in [1u16, 2, 1000] {
                    if let Some(cap) = CapabilityId::try_from_u16(reserved) {
                        assert_eq!(
                            BoundTask::try_from_plan_task(cap, &task),
                            Err(TaskBindingError::ReservedTaskCapability(cap))
                        );
                    }
                }
                for above in [LAST_TASK_CAPABILITY_ID + 1, u16::MAX] {
                    if let Some(cap) = CapabilityId::try_from_u16(above) {
                        assert_eq!(
                            BoundTask::try_from_plan_task(cap, &task),
                            Err(TaskBindingError::TaskCapabilityOutOfRange(cap))
                        );
                    }
                }
            }
        }
    }
}

mod task_graph {
    use super::*;

    mod compile_with_gate_loop {
        use symbiote_petri::FireError;

        use symbiote_plan::{
            BoundGate, BoundGatePass, FIRST_GATE_CAPABILITY_ID, FIRST_GATE_PASS_CAPABILITY_ID,
            GATE_FAIL_GUARD, GATE_PASS_GUARD, LAST_GATE_CAPABILITY_ID,
            LAST_GATE_PASS_CAPABILITY_ID, MaxTaskTries, TaskAttempt, TaskBinding, TaskBindingBody,
            TaskBindingError, TaskTryNumber, WORK_DONE_GUARD,
        };

        use super::*;

        fn assert_diamond_gate_bindings<'a>(
            compiled: &'a CompiledPlan,
            a_id: &TaskId,
            t1: TaskTryNumber,
            t2: TaskTryNumber,
        ) -> Result<[&'a symbiote_plan::TaskBinding; 6], Box<dyn Error>> {
            assert_eq!(compiled.bindings_for_task(a_id).len(), 6);
            let w1 = compiled.work_binding_for_task(a_id, t1).ok_or("w1")?;
            let g1 = compiled.gate_binding_for_task(a_id, t1).ok_or("g1")?;
            let p1 = compiled.gate_pass_binding_for_task(a_id, t1).ok_or("p1")?;
            let w2 = compiled.work_binding_for_task(a_id, t2).ok_or("w2")?;
            let g2 = compiled.gate_binding_for_task(a_id, t2).ok_or("g2")?;
            let p2 = compiled.gate_pass_binding_for_task(a_id, t2).ok_or("p2")?;
            assert_eq!(w1.kind(), PlanStepKind::Task);
            assert_eq!(g1.kind(), PlanStepKind::Gate);
            assert_eq!(p1.kind(), PlanStepKind::GatePass);
            assert!(g1.gate().is_some());
            assert!(p1.gate_pass().is_some());
            assert_eq!(g1.task(), None);
            assert_eq!(g1.title(), None);
            assert_eq!(g1.description(), None);
            assert_eq!(g1.status(), None);
            assert_eq!(g1.depends_on(), []);
            assert_eq!(g1.git_branch(), None);
            assert_eq!(g1.git_worktree_path(), None);
            assert_eq!(g1.assignee(), None);
            assert_eq!(g1.gate_pass(), None);
            assert_eq!(p1.gate(), None);
            assert_eq!(w1.gate(), None);
            assert_eq!(w1.gate_pass(), None);
            assert_eq!(w1.capability_id(), CapabilityId::const_new::<1001>());
            assert_eq!(g1.capability_id(), CapabilityId::const_new::<2025>());
            assert_eq!(p1.capability_id(), CapabilityId::const_new::<3049>());
            assert_eq!(w2.capability_id(), CapabilityId::const_new::<1002>());
            assert_eq!(g2.capability_id(), CapabilityId::const_new::<2026>());
            assert_eq!(p2.capability_id(), CapabilityId::const_new::<3050>());
            assert_eq!(w1.attempt().map(|a| *a.try_number()), Some(t1));
            assert_eq!(g2.attempt().map(|a| *a.try_number()), Some(t2));
            assert_eq!(p2.attempt().map(|a| *a.try_number()), Some(t2));
            Ok([w1, g1, p1, w2, g2, p2])
        }

        #[test]
        fn compiles_diamond_gate_loop_routes_retries_and_blocks_dependents_on_failure() -> TestResult
        {
            let graph = TaskGraph::try_new(vec![
                make_task("T-A", TaskStatus::Pending, &[])?,
                make_task("T-B", TaskStatus::Pending, &["T-A"])?,
                make_task("T-C", TaskStatus::Pending, &["T-A"])?,
                make_task("T-D", TaskStatus::Pending, &["T-C", "T-B"])?,
            ])?;
            let max_tries = MaxTaskTries::try_from_u8(2).ok_or("tries")?;
            let compiled = graph.compile_with_gate_loop(PlanFilter::All, max_tries)?;
            assert_eq!(compiled.gate_loop_max_tries(), Some(max_tries));
            assert!(!compiled.has_plan_fork());
            assert!(!compiled.has_plan_join());
            // 4 tasks * 2 tries * 3 transitions = 24 transitions
            assert_eq!(compiled.workflow().net().transitions().len(), 24);
            assert_eq!(compiled.bindings().len(), 24);
            // 2 endpoints + 4 dep edges + 4 * 2 * 2 internal places = 22 places
            assert_eq!(compiled.workflow().net().places().len(), 22);

            let a_id = id("T-A")?;
            let t1 = TaskTryNumber::FIRST;
            let t2 = TaskTryNumber::try_from_u8(2).ok_or("t2")?;
            let [w1, g1, p1, w2, g2, p2] = assert_diamond_gate_bindings(&compiled, &a_id, t1, t2)?;

            // Drive T-A: W1(done=1) -> G1(fail=2) -> W2(done=1) -> G2(pass=1) -> Pass2(1)
            let wf = compiled.workflow();
            let mut marking = wf.initial_marking(ColoredToken::new(1u64, 1u64, WORK_DONE_GUARD));
            marking = wf
                .fire(
                    &marking,
                    w1.transition_id(),
                    &[0],
                    &ColoredToken::new(2, 2, WORK_DONE_GUARD),
                )?
                .marking()
                .clone();
            marking = wf
                .fire(
                    &marking,
                    g1.transition_id(),
                    &[0],
                    &ColoredToken::new(3, 3, GATE_FAIL_GUARD),
                )?
                .marking()
                .clone();
            // Pass1 must be blocked on GATE_FAIL_GUARD while W2 is enabled!
            assert!(matches!(
                wf.fire(
                    &marking,
                    p1.transition_id(),
                    &[0],
                    &ColoredToken::new(4, 4, GATE_PASS_GUARD)
                ),
                Err(FireError::GuardMismatch { .. })
            ));
            marking = wf
                .fire(
                    &marking,
                    w2.transition_id(),
                    &[0],
                    &ColoredToken::new(5, 5, WORK_DONE_GUARD),
                )?
                .marking()
                .clone();
            // Exhausting try 2 with GATE_FAIL_GUARD leaves token unmatched: Pass2 fails guard and T-B stays blocked.
            let exhausted = wf
                .fire(
                    &marking,
                    g2.transition_id(),
                    &[0],
                    &ColoredToken::new(6, 6, GATE_FAIL_GUARD),
                )?
                .marking()
                .clone();
            assert!(matches!(
                wf.fire(
                    &exhausted,
                    p2.transition_id(),
                    &[0],
                    &ColoredToken::new(7, 7, GATE_PASS_GUARD)
                ),
                Err(FireError::GuardMismatch { .. })
            ));
            let b_w1 = compiled.work_binding_for_task(&id("T-B")?, t1).ok_or("b_w1")?;
            assert!(!wf.is_enabled(&exhausted, b_w1.transition_id(), &[0]));

            // Passing G2 unblocks Pass2 -> both T-B and T-C!
            let passed = wf
                .fire(
                    &marking,
                    g2.transition_id(),
                    &[0],
                    &ColoredToken::new(8, 8, GATE_PASS_GUARD),
                )?
                .marking()
                .clone();
            let after_a = wf
                .fire(&passed, p2.transition_id(), &[0], &ColoredToken::new(9, 9, GATE_PASS_GUARD))?
                .marking()
                .clone();
            assert!(wf.is_enabled(&after_a, b_w1.transition_id(), &[0]));
            let c_w1 = compiled.work_binding_for_task(&id("T-C")?, t1).ok_or("c_w1")?;
            assert!(wf.is_enabled(&after_a, c_w1.transition_id(), &[0]));
            Ok(())
        }

        #[test]
        fn compiles_wide_gate_loop_enforces_limits_and_validates_gate_bindings() -> TestResult {
            let a_id = id("T-A")?;
            let max_tries = MaxTaskTries::try_from_u8(2).ok_or("tries")?;
            let t1 = TaskTryNumber::FIRST;

            // Multi-root + multi-leaf with fork and join also compiles cleanly.
            let wide = TaskGraph::try_new(vec![
                make_task("T-1", TaskStatus::Pending, &[])?,
                make_task("T-2", TaskStatus::Pending, &[])?,
            ])?;
            let wide_compiled = wide.compile_with_gate_loop(PlanFilter::All, MaxTaskTries::ONE)?;
            assert!(wide_compiled.has_plan_fork());
            assert!(wide_compiled.has_plan_join());
            assert_eq!(wide_compiled.workflow().net().transitions().len(), 8);
            assert_eq!(wide_compiled.workflow().net().places().len(), 10);
            let t2_work = wide_compiled.work_binding_for_task(&id("T-2")?, t1).ok_or("t2 work")?;
            assert_eq!(t2_work.kind(), PlanStepKind::Task);

            // Rejects empty subgraph and output-port overflow in gate-loop mode.
            let done_only =
                TaskGraph::try_new(vec![make_task("T-DONE", TaskStatus::Completed, &[])?])?;
            assert_eq!(
                done_only.compile_with_gate_loop(PlanFilter::Runnable, MaxTaskTries::ONE),
                Err(CompileError::EmptySubgraph { filter: PlanFilter::Runnable })
            );
            let mut fanout_tasks = vec![make_task("T-ROOT", TaskStatus::Pending, &[])?];
            for idx in 0..=MAX_OUTPUT_PLACES {
                fanout_tasks.push(make_task(
                    &format!("T-C-{idx:03}"),
                    TaskStatus::Pending,
                    &["T-ROOT"],
                )?);
            }
            let fanout_graph = TaskGraph::try_new(fanout_tasks)?;
            assert_eq!(
                fanout_graph.compile_with_gate_loop(PlanFilter::All, MaxTaskTries::ONE),
                Err(CompileError::OutputPortLimitExceeded {
                    task_id: Some(id("T-ROOT")?),
                    count: MAX_OUTPUT_PLACES + 1,
                    max: MAX_OUTPUT_PLACES,
                })
            );

            // BoundGate / BoundGatePass range validation and serde round-trips.
            let attempt = TaskAttempt::try_new(t1, max_tries)?;
            let low_gate = CapabilityId::const_new::<2024>();
            let ok_gate = CapabilityId::const_new::<FIRST_GATE_CAPABILITY_ID>();
            let high_gate = CapabilityId::const_new::<3049>();
            assert_eq!(
                BoundGate::try_new(low_gate, a_id.clone(), attempt),
                Err(TaskBindingError::GateCapabilityOutOfRange(low_gate))
            );
            assert_eq!(
                BoundGate::try_new(high_gate, a_id.clone(), attempt),
                Err(TaskBindingError::GateCapabilityOutOfRange(high_gate))
            );
            let bound_gate = BoundGate::try_new(ok_gate, a_id.clone(), attempt)?;
            assert_eq!(bound_gate.capability_id(), ok_gate);
            assert_eq!(bound_gate.task_id(), &a_id);
            assert_eq!(bound_gate.attempt(), attempt);
            let gate_binding = TaskBinding::for_gate(TransitionId::const_new::<2>(), bound_gate);
            assert!(matches!(gate_binding.body(), TaskBindingBody::Gate(_)));
            assert_eq!(gate_binding.task_id(), Some(&a_id));

            let low_pass = CapabilityId::const_new::<LAST_GATE_CAPABILITY_ID>();
            let ok_pass = CapabilityId::const_new::<FIRST_GATE_PASS_CAPABILITY_ID>();
            let high_pass = CapabilityId::const_new::<4073>();
            assert_eq!(
                BoundGatePass::try_new(low_pass, a_id.clone(), attempt),
                Err(TaskBindingError::GatePassCapabilityOutOfRange(low_pass))
            );
            assert_eq!(
                BoundGatePass::try_new(high_pass, a_id.clone(), attempt),
                Err(TaskBindingError::GatePassCapabilityOutOfRange(high_pass))
            );
            let bound_pass = BoundGatePass::try_new(ok_pass, a_id.clone(), attempt)?;
            assert_eq!(bound_pass.capability_id(), ok_pass);
            assert_eq!(bound_pass.task_id(), &a_id);
            assert_eq!(bound_pass.attempt(), attempt);
            let plan_task =
                PlanTask::new(a_id.clone(), TaskTitle::from_str("Work")?, TaskStatus::Pending);
            let attached = symbiote_plan::BoundTask::try_from_plan_task(
                CapabilityId::const_new::<1001>(),
                &plan_task,
            )?
            .with_attempt(attempt);
            assert_eq!(attached.attempt(), Some(attempt));
            let pass_binding =
                TaskBinding::for_gate_pass(TransitionId::const_new::<3>(), bound_pass);
            assert!(matches!(pass_binding.body(), TaskBindingBody::GatePass(_)));
            assert_eq!(pass_binding.task_id(), Some(&a_id));
            assert_ne!(TaskBindingError::GateCapabilityOutOfRange(low_gate).to_string(), "");
            assert_ne!(TaskBindingError::GatePassCapabilityOutOfRange(low_pass).to_string(), "");
            assert_eq!(LAST_GATE_PASS_CAPABILITY_ID, 4072);

            #[cfg(feature = "serde")]
            {
                for binding in wide_compiled.bindings().values() {
                    let encoded = serde_json::to_string(binding)?;
                    let decoded: TaskBinding = serde_json::from_str(&encoded)?;
                    assert_eq!(&decoded, binding);
                }
                let bad_gate = serde_json::to_string(&gate_binding)?.replace("2025", "2024");
                assert!(serde_json::from_str::<TaskBinding>(&bad_gate).is_err());
                let bad_pass = serde_json::to_string(&pass_binding)?.replace("3049", "3048");
                assert!(serde_json::from_str::<TaskBinding>(&bad_pass).is_err());
            }
            Ok(())
        }

        #[test]
        fn rejects_gate_loop_root_leaf_transition_and_place_limits() -> TestResult {
            let mut wide_roots = Vec::with_capacity(MAX_OUTPUT_PLACES + 1);
            for idx in 0..=MAX_OUTPUT_PLACES {
                wide_roots.push(make_task(&format!("R-{idx:03}"), TaskStatus::Pending, &[])?);
            }
            assert_eq!(
                TaskGraph::try_new(wide_roots)?
                    .compile_with_gate_loop(PlanFilter::All, MaxTaskTries::ONE),
                Err(CompileError::OutputPortLimitExceeded {
                    task_id: None,
                    count: MAX_OUTPUT_PLACES + 1,
                    max: MAX_OUTPUT_PLACES,
                })
            );

            let mut wide_leaves = vec![
                make_task("R0", TaskStatus::Pending, &[])?,
                make_task("M1", TaskStatus::Pending, &["R0"])?,
                make_task("M2", TaskStatus::Pending, &["R0"])?,
            ];
            for idx in 0..=MAX_INPUT_PORTS {
                let parent = if idx < 33 { "M1" } else { "M2" };
                wide_leaves.push(make_task(
                    &format!("L-{idx:03}"),
                    TaskStatus::Pending,
                    &[parent],
                )?);
            }
            assert_eq!(
                TaskGraph::try_new(wide_leaves)?
                    .compile_with_gate_loop(PlanFilter::All, MaxTaskTries::ONE),
                Err(CompileError::InputPortLimitExceeded {
                    count: MAX_INPUT_PORTS + 1,
                    max: MAX_INPUT_PORTS,
                })
            );

            let mut long_chain = Vec::with_capacity(200);
            for idx in 0..200usize {
                let prev = (idx > 0).then(|| format!("C-{:03}", idx - 1));
                let deps: Vec<&str> = prev.as_deref().into_iter().collect();
                long_chain.push(make_task(&format!("C-{idx:03}"), TaskStatus::Pending, &deps)?);
            }
            assert_eq!(
                TaskGraph::try_new(long_chain)?
                    .compile_with_gate_loop(PlanFilter::All, MaxTaskTries::DEFAULT),
                Err(CompileError::TransitionLimitExceeded { required: 1800, max: MAX_TRANSITIONS })
            );

            let mut dense_tasks = Vec::with_capacity(100);
            for idx in 0..100usize {
                let start = idx.saturating_sub(11);
                let mut dep_names = Vec::new();
                for dep in start..idx {
                    dep_names.push(format!("D-{dep:03}"));
                }
                let dep_refs: Vec<&str> =
                    dep_names.iter().map(alloc::string::String::as_str).collect();
                dense_tasks.push(make_task(
                    &format!("D-{idx:03}"),
                    TaskStatus::Pending,
                    &dep_refs,
                )?);
            }
            assert_eq!(
                TaskGraph::try_new(dense_tasks)?
                    .compile_with_gate_loop(PlanFilter::All, MaxTaskTries::ONE),
                Err(CompileError::PlaceLimitExceeded { required: 1236, max: MAX_PLACES })
            );
            Ok(())
        }
    }
}

mod compile_with_gate_trials {
    use super::*;
    use symbiote_plan::MaxTaskTries;

    #[test]
    fn adds_no_attempt_or_worker_metadata_and_preserves_unmarked_nets() -> TestResult {
        let graph = TaskGraph::try_new(vec![make_task("T-A", TaskStatus::Pending, &[])?])?;
        let tries = MaxTaskTries::ONE;
        let compiled = graph.compile_with_gate_trials(PlanFilter::All, tries, |_| 1)?;

        assert_eq!(compiled.bindings().len(), 4);
        let trial = compiled.binding(CapabilityId::const_new::<4073>()).ok_or("trial")?;
        assert_eq!(trial.kind(), PlanStepKind::GateTrial);
        assert!(trial.kind().is_gate());
        assert_eq!(trial.task_id(), Some(&id("T-A")?));
        assert_eq!(trial.attempt(), None);
        assert_eq!(trial.task(), None);
        assert_eq!(trial.gate(), None);
        assert_eq!(trial.gate_pass(), None);
        assert_eq!(trial.title(), None);
        assert_eq!(trial.description(), None);
        assert_eq!(trial.status(), None);
        assert_eq!(trial.depends_on(), []);
        assert_eq!(trial.git_branch(), None);
        assert_eq!(trial.git_worktree_path(), None);
        assert_eq!(trial.assignee(), None);
        #[cfg(feature = "serde")]
        {
            let wire = serde_json::to_string(trial)?;
            let mut raw: serde_json::Value = serde_json::from_str(&wire)?;
            assert_eq!(
                raw,
                serde_json::json!({
                    "kind":"gate_trial", "capability_id":4073, "transition_id":1, "task_id":"T-A"
                })
            );
            assert_eq!(&serde_json::from_str::<symbiote_plan::TaskBinding>(&wire)?, trial);
            raw["capability_id"] = 4074.into();
            assert!(serde_json::from_str::<symbiote_plan::TaskBinding>(&raw.to_string()).is_err());
        }
        assert_eq!(
            graph.compile_with_gate_trials(PlanFilter::All, tries, |_| 0)?,
            graph.compile_with_gate_loop(PlanFilter::All, tries)?
        );
        Ok(())
    }

    #[test]
    fn rejects_excess_trials_before_allocating_places() -> TestResult {
        let graph = TaskGraph::try_new(vec![make_task("T-A", TaskStatus::Pending, &[])?])?;
        assert_eq!(
            graph.compile_with_gate_trials(PlanFilter::All, MaxTaskTries::ONE, |_| usize::MAX),
            Err(CompileError::TransitionLimitExceeded {
                required: usize::MAX,
                max: MAX_TRANSITIONS
            })
        );
        Ok(())
    }

    #[test]
    fn invokes_trial_count_once_per_selected_task_in_topological_order_even_on_port_overflow()
    -> TestResult {
        let seen = core::cell::RefCell::new(Vec::new());
        let record = |tid: &TaskId| {
            seen.borrow_mut().push(tid.clone());
            1
        };

        // 65 independent roots trigger PlanFork overflow, yet trial_count must still run once
        // per selected task in topological order.
        let mut fork_tasks = Vec::with_capacity(MAX_OUTPUT_PLACES + 1);
        for i in (0..=MAX_OUTPUT_PLACES).rev() {
            fork_tasks.push(make_task(&format!("R-{i:03}"), TaskStatus::Pending, &[])?);
        }
        let g_fork = TaskGraph::try_new(fork_tasks)?;
        let expected_fork_order: Vec<TaskId> =
            g_fork.tasks().iter().map(|t| t.id().clone()).collect();
        assert_eq!(
            g_fork.compile_with_gate_trials(PlanFilter::All, MaxTaskTries::ONE, record),
            Err(CompileError::OutputPortLimitExceeded {
                task_id: None,
                count: MAX_OUTPUT_PLACES + 1,
                max: MAX_OUTPUT_PLACES,
            })
        );
        assert_eq!(*seen.borrow(), expected_fork_order);

        // Task output-port overflow also invokes trial_count once per selected task in
        // topological order.
        seen.borrow_mut().clear();
        let mut fanout_tasks = vec![make_task("T-ROOT", TaskStatus::Pending, &[])?];
        for i in 0..=MAX_OUTPUT_PLACES {
            fanout_tasks.push(make_task(&format!("L-{i:03}"), TaskStatus::Pending, &["T-ROOT"])?);
        }
        let g_fanout = TaskGraph::try_new(fanout_tasks)?;
        let expected_fanout_order: Vec<TaskId> =
            g_fanout.tasks().iter().map(|t| t.id().clone()).collect();
        assert_eq!(
            g_fanout.compile_with_gate_trials(PlanFilter::All, MaxTaskTries::ONE, record),
            Err(CompileError::OutputPortLimitExceeded {
                task_id: Some(id("T-ROOT")?),
                count: MAX_OUTPUT_PLACES + 1,
                max: MAX_OUTPUT_PLACES,
            })
        );
        assert_eq!(*seen.borrow(), expected_fanout_order);

        // Empty selection invokes trial_count zero times and fails with EmptySubgraph.
        seen.borrow_mut().clear();
        let g_done = TaskGraph::try_new(vec![make_task("T-DONE", TaskStatus::Completed, &[])?])?;
        assert_eq!(
            g_done.compile_with_gate_trials(PlanFilter::Runnable, MaxTaskTries::ONE, record),
            Err(CompileError::EmptySubgraph { filter: PlanFilter::Runnable })
        );
        assert!(seen.borrow().is_empty());
        Ok(())
    }
}
