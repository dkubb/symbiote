use core::str::FromStr as _;
use std::fs;
use std::path::PathBuf;

use symbiote_plan::{
    PlanFilter, PlanTask, PlanYaml, TaskGraph, TaskId, TaskStatus, TaskTitle, parse_plan_yaml,
};
use symbiote_scheduler::{CapabilityPriorityRanker, Capacity, CausalFifoRanker};

use super::{
    PlanRunOptions, count_transitive_edges, execute_compiled_plan, run_plan_to_petri_chaos,
    verify_causal_and_context_retention, verify_compiled_plan_metadata,
    verify_compiled_plan_wiring,
};
use crate::fault::{FaultProfile, Percent};

fn make_task(id_num: usize, dep_nums: &[usize]) -> Option<PlanTask> {
    let id = TaskId::from_str(&format!("T-{id_num:02}")).ok()?;
    let title = TaskTitle::from_str(&format!("Scale task {id_num}")).ok()?;
    let mut deps = Vec::with_capacity(dep_nums.len());
    for &dep in dep_nums {
        deps.push(TaskId::from_str(&format!("T-{dep:02}")).ok()?);
    }
    Some(PlanTask::new(id, title, TaskStatus::Pending).with_depends_on(deps))
}

fn build_sixty_four_task_transitive_multi_diamond() -> Option<TaskGraph> {
    let mut tasks = Vec::with_capacity(64);
    tasks.push(make_task(0, &[])?);
    for stage in 0..21 {
        let hub = stage * 3;
        let left = hub + 1;
        let right = hub + 2;
        let join = hub + 3;
        tasks.push(make_task(left, &[hub])?);
        tasks.push(make_task(right, &[hub])?);
        tasks.push(make_task(join, &[left, right, hub])?);
    }
    TaskGraph::try_new(tasks).ok()
}

fn build_eighty_four_task_multi_root_scale_plan() -> Option<TaskGraph> {
    let mut tasks = Vec::with_capacity(84);
    // 3 roots (T-00, T-01, T-02).
    for root in 0..3 {
        tasks.push(make_task(root, &[])?);
    }
    // 21 overlapping stages of 3 tasks each (T-03..T-65) with transitive shortcuts every 3rd stage.
    for stage in 0..21 {
        let prev = stage * 3;
        let base = (stage + 1) * 3;
        let mut deps_a = vec![prev, prev + 1];
        if stage >= 2 && stage % 3 == 2 {
            deps_a.push((stage - 2) * 3);
        }
        tasks.push(make_task(base, &deps_a)?);
        tasks.push(make_task(base + 1, &[prev + 1, prev + 2])?);
        tasks.push(make_task(base + 2, &[prev + 2, prev])?);
    }
    // 18 leaves (T-66..T-83) fanning out from the final stage (T-63, T-64, T-65).
    for leaf_offset in 0..18 {
        let parent = 63 + (leaf_offset % 3);
        tasks.push(make_task(66 + leaf_offset, &[parent])?);
    }
    TaskGraph::try_new(tasks).ok()
}

fn build_sixty_four_task_overlapping_diamond_ladder() -> Option<TaskGraph> {
    let mut tasks = Vec::with_capacity(64);
    tasks.push(make_task(0, &[])?);
    tasks.push(make_task(1, &[0])?);
    tasks.push(make_task(2, &[0])?);
    for step in 1..31 {
        let prev_left = step * 2 - 1;
        let prev_right = step * 2;
        tasks.push(make_task(step * 2 + 1, &[prev_left, prev_right])?);
        tasks.push(make_task(step * 2 + 2, &[prev_right])?);
    }
    tasks.push(make_task(63, &[61, 62])?);
    TaskGraph::try_new(tasks).ok()
}

fn assert_plan_scales_across_capacities(
    graph: &TaskGraph,
    task_outputs: usize,
    seed: u64,
) -> usize {
    let compiled_res = graph.compile(PlanFilter::All);
    assert!(compiled_res.is_ok(), "compile failed: {compiled_res:?}");
    if let Ok(compiled) = compiled_res {
        assert!(verify_compiled_plan_metadata(graph, &compiled));
        let cap1 = execute_compiled_plan(
            &compiled,
            &CausalFifoRanker,
            &PlanRunOptions {
                seed,
                capacity: Capacity::const_new::<1>(),
                profile: FaultProfile::clean(),
                hostile_pct: Percent::ZERO,
                clean: true,
                task_outputs,
                max_ticks: super::MAX_PLAN_TICKS,
            },
        );
        assert!(cap1.is_ok(), "capacity-1 run failed: {cap1:?}");
        let cap4 = execute_compiled_plan(
            &compiled,
            &CapabilityPriorityRanker,
            &PlanRunOptions {
                seed,
                capacity: Capacity::const_new::<4>(),
                profile: FaultProfile::clean(),
                hostile_pct: Percent::ZERO,
                clean: true,
                task_outputs,
                max_ticks: super::MAX_PLAN_TICKS,
            },
        );
        assert!(cap4.is_ok(), "capacity-4 run failed: {cap4:?}");
        if let (Ok(run1), Ok(run4)) = (cap1, cap4) {
            assert_eq!(run1.final_context_items, run4.final_context_items);
            let synth = compiled.bindings().len() - compiled.task_order().len();
            assert_eq!(
                run1.final_context_items.len(),
                1 + compiled.task_order().len() * task_outputs + synth
            );
            assert!(run1.confluence_trials_passed >= 4);
            assert!(run4.confluence_trials_passed >= 4);
        }
        count_transitive_edges(&compiled)
    } else {
        0
    }
}

mod run_plan_to_petri_chaos {
    use super::*;

    #[test]
    fn forty_random_plans_compile_and_converge_across_filters_and_capacities() {
        let mut saw_all = false;
        let mut saw_runnable = false;
        let mut saw_pending = false;
        let mut saw_fork = false;
        let mut saw_join = false;
        let mut total_transitive_edges = 0usize;
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;
        let mut total_refused = 0usize;

        for seed in 1u64..=40 {
            let res = run_plan_to_petri_chaos(seed);
            assert!(res.is_ok(), "plan chaos seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert!(rep.differential_capacity_verified);
                assert!(rep.compiled_tasks >= 1);
                assert!(rep.yaml_faults_rejected >= 34);
                assert_eq!(rep.graph_faults_rejected, 3);
                assert!(rep.confluence_trials_passed >= 14);
                match rep.filter {
                    PlanFilter::All => saw_all = true,
                    PlanFilter::Runnable => saw_runnable = true,
                    PlanFilter::PendingOnly => saw_pending = true,
                }
                if rep.has_plan_fork {
                    saw_fork = true;
                }
                if rep.has_plan_join {
                    saw_join = true;
                }
                total_transitive_edges += rep.transitive_edges;
                total_crashes += rep.crashes_recovered;
                total_store_faults += rep.store_faults_recovered;
                total_refused += rep.reports_refused;
            }
        }

        assert!(saw_all);
        assert!(saw_runnable);
        assert!(saw_pending);
        assert!(saw_fork);
        assert!(saw_join);
        assert!(total_transitive_edges > 0);
        assert!(total_crashes > 0);
        assert!(total_store_faults > 0);
        assert!(total_refused > 0);
    }

    fn miswire_task_input_producer(
        compiled: &symbiote_plan::CompiledPlan,
        old_producer: &str,
        new_producer: &str,
        consumer: &str,
    ) -> Option<symbiote_petri::WorkflowNet<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>>
    {
        use symbiote_petri::{PetriNet, PlaceId, Transition, WorkflowNet};

        let tr_old =
            compiled.binding_for_task(&TaskId::from_str(old_producer).ok()?)?.transition_id();
        let tr_new =
            compiled.binding_for_task(&TaskId::from_str(new_producer).ok()?)?.transition_id();
        let tr_dst = compiled.binding_for_task(&TaskId::from_str(consumer).ok()?)?.transition_id();
        let orig_wf = compiled.workflow();
        let dst_in = orig_wf.net().transition(tr_dst)?.inputs()[0].place();
        let mut mutated_trs = Vec::new();
        for tr in orig_wf.net().transitions() {
            if tr.id() == tr_old {
                let outs: Vec<PlaceId> =
                    tr.outputs().iter().copied().filter(|&p| p != dst_in).collect();
                let cap = compiled.binding_for_transition(tr.id())?.capability_id();
                mutated_trs
                    .push(Transition::try_atomic(tr.id(), tr.inputs().to_vec(), outs, cap).ok()?);
            } else if tr.id() == tr_new {
                let mut outs = tr.outputs().to_vec();
                outs.push(dst_in);
                let cap = compiled.binding_for_transition(tr.id())?.capability_id();
                mutated_trs
                    .push(Transition::try_atomic(tr.id(), tr.inputs().to_vec(), outs, cap).ok()?);
            } else {
                mutated_trs.push(tr.clone());
            }
        }
        let net = PetriNet::try_new(orig_wf.net().places().to_vec(), mutated_trs).ok()?;
        WorkflowNet::try_new(net, orig_wf.entry(), orig_wf.exit(), Vec::new()).ok()
    }

    #[test]
    fn miswired_dependency_from_sibling_fails_both_wiring_and_ancestor_oracles() {
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::SessionId;
        use symbiote_petri::GuardTag;
        use symbiote_runtime::{
            Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore, TickOutcome,
        };
        use symbiote_scheduler::SchedulerPolicy;

        let checked = (|| -> Option<()> {
            let graph = TaskGraph::try_new(vec![
                make_task(0, &[])?,
                make_task(1, &[0])?,
                make_task(2, &[1])?,
                make_task(3, &[0])?,
            ])
            .ok()?;
            let compiled = graph.compile(PlanFilter::All).ok()?;
            assert!(verify_compiled_plan_metadata(&graph, &compiled));

            let mutated_wf = miswire_task_input_producer(&compiled, "T-00", "T-01", "T-03")?;
            let expected_leaves = super::super::expected_plan_leaves(&graph);
            assert!(!verify_compiled_plan_wiring(&mutated_wf, &compiled, &expected_leaves));

            let worker = super::super::build_plan_worker(
                &compiled,
                11,
                FaultProfile::clean(),
                Percent::ZERO,
                true,
                1,
            );
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<88>(),
                        mutated_wf,
                        Context::try_new(vec!["plan-root".to_owned()]).ok()?,
                        GuardTag::const_new::<1>(),
                    )
                    .ok()?,
            );
            let mut exit_tokens = Vec::new();
            for _ in 0..128 {
                match coord.tick().ok()? {
                    TickOutcome::Completed(tokens) => {
                        exit_tokens = tokens;
                        break;
                    }
                    TickOutcome::Blocked(_) => {
                        let _ = coord.worker_mut().step_delivery();
                    }
                    TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. } => {}
                    TickOutcome::Stuck(_)
                    | TickOutcome::Idle
                    | TickOutcome::ReportDropped { .. } => break,
                }
            }
            assert_eq!(exit_tokens.len(), 1);
            let final_items = coord.contexts().get(*exit_tokens[0].data())?.items().to_vec();
            let snap = coord.store().load_snapshot().ok()?;
            assert_eq!(
                verify_causal_and_context_retention(
                    &compiled,
                    &snap,
                    coord.contexts(),
                    &final_items,
                    1,
                ),
                Err(crate::oracle::OracleError::StateMismatch {
                    field: "plan_task_input_exact_ancestors",
                })
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn transitive_shortcut_retains_direct_ancestor_data_after_control_input_splice() {
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{CapabilityId, SessionId};
        use symbiote_petri::{
            GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
        };
        use symbiote_runtime::{
            Coordinator, DeterministicEnv, ExpansionProposal, InMemoryEventLogStore, TickOutcome,
        };
        use symbiote_scheduler::SchedulerPolicy;

        use crate::rng::SimSeed;
        use crate::worker::{CapabilityBehavior, SimWorker};

        let checked = (|| -> Option<()> {
            // Compile A -> B -> C plus transitive shortcut A -> C.
            let graph = TaskGraph::try_new(vec![
                make_task(0, &[])?,
                make_task(1, &[0])?,
                make_task(2, &[0, 1])?,
            ])
            .ok()?;
            let compiled = graph.compile(PlanFilter::All).ok()?;
            let cap_a = compiled.binding_for_task(&TaskId::from_str("T-00").ok()?)?.capability_id();
            let cap_b = compiled.binding_for_task(&TaskId::from_str("T-01").ok()?)?.capability_id();
            let cap_c = compiled.binding_for_task(&TaskId::from_str("T-02").ok()?)?.capability_id();
            let cap_child = CapabilityId::const_new::<900>();

            // Child workflow whose sole input is PortKind::Control so it resets B's lineage to [x].
            let p_in = PlaceId::const_new::<1>();
            let p_out = PlaceId::const_new::<2>();
            let child_tr = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::control(p_in, None)],
                vec![p_out],
                cap_child,
            )
            .ok()?;
            let child_net = PetriNet::try_new(vec![p_in, p_out], vec![child_tr]).ok()?;
            let child_wf = WorkflowNet::try_new(child_net, p_in, p_out, Vec::new()).ok()?;

            let g1 = GuardTag::const_new::<1>();
            let mut worker = SimWorker::new(SimSeed(7), FaultProfile::clean());
            let _ = worker.register_capability(cap_a, CapabilityBehavior::ok("a"));
            let _ = worker.register_capability(
                cap_b,
                CapabilityBehavior {
                    expansion: Some(ExpansionProposal::Inline(child_wf)),
                    ..CapabilityBehavior::ok("b")
                },
            );
            let _ = worker.register_capability(cap_child, CapabilityBehavior::ok("x"));
            let _ = worker.register_capability(cap_c, CapabilityBehavior::ok("c"));

            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            drop(
                coord
                    .start_session(
                        SessionId::const_new::<99>(),
                        compiled.workflow().clone(),
                        Context::empty(),
                        g1,
                    )
                    .ok()?,
            );

            let mut exit_tokens = Vec::new();
            for _ in 0..64 {
                match coord.tick().ok()? {
                    TickOutcome::Completed(tokens) => {
                        exit_tokens = tokens;
                        break;
                    }
                    TickOutcome::Blocked(_) => {
                        let _ = coord.worker_mut().step_delivery();
                    }
                    TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. } => {}
                    TickOutcome::Stuck(_)
                    | TickOutcome::Idle
                    | TickOutcome::ReportDropped { .. } => break,
                }
            }
            assert_eq!(exit_tokens.len(), 1);
            let final_ctx = coord.contexts().get(*exit_tokens[0].data())?;
            // C must retain A's direct dependency item `a` alongside spliced child's `x` and own `c`.
            assert_eq!(final_ctx.items(), &["a", "x", "c"]);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn sixty_four_task_transitive_multi_diamond_scales_without_context_explosion() {
        let graph = build_sixty_four_task_transitive_multi_diamond();
        assert!(graph.is_some());
        if let Some(dag) = graph {
            assert_eq!(dag.len(), 64);
            let control_w1 = assert_plan_scales_across_capacities(&dag, 1, 101);
            let control_w2 = assert_plan_scales_across_capacities(&dag, 2, 102);
            assert_eq!(control_w1, 21);
            assert_eq!(control_w2, 21);
        }
    }

    #[test]
    fn sixty_four_task_overlapping_nontransitive_diamond_scales_without_explosion() {
        let graph = build_sixty_four_task_overlapping_diamond_ladder();
        assert!(graph.is_some());
        if let Some(dag) = graph {
            assert_eq!(dag.len(), 64);
            let control_w1 = assert_plan_scales_across_capacities(&dag, 1, 201);
            let control_w2 = assert_plan_scales_across_capacities(&dag, 2, 202);
            assert_eq!(control_w1, 0);
            assert_eq!(control_w2, 0);
        }
    }

    #[test]
    fn eighty_four_task_multi_root_fixture_scales_across_width_one_and_two() {
        let graph = build_eighty_four_task_multi_root_scale_plan();
        assert!(graph.is_some());
        if let Some(dag) = graph {
            assert_eq!(dag.len(), 84);
            let transitive_w1 = assert_plan_scales_across_capacities(&dag, 1, 301);
            let transitive_w2 = assert_plan_scales_across_capacities(&dag, 2, 302);
            assert!(transitive_w1 > 0);
            assert_eq!(transitive_w1, transitive_w2);
        }
    }

    fn check_absent_marker(path: &std::path::Path, err: &std::io::Error) -> Result<(), String> {
        if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) {
            Ok(())
        } else {
            Err(format!("cannot inspect checkout marker `{}`: {err}", path.display()))
        }
    }

    fn has_checkout_root_markers(dir: &std::path::Path) -> Result<bool, String> {
        let git_path = dir.join(".git");
        match fs::symlink_metadata(&git_path) {
            Ok(_) => return Ok(true),
            Err(err) => check_absent_marker(&git_path, &err)?,
        }
        let manifest_path = dir.join("xtask/Cargo.toml");
        match fs::metadata(&manifest_path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) => {
                check_absent_marker(&manifest_path, &err)?;
                Ok(false)
            }
        }
    }

    fn any_ancestor_has_checkout_root_markers<'a>(
        ancestors: impl Iterator<Item = &'a std::path::Path>,
    ) -> Result<bool, String> {
        for ancestor in ancestors {
            if has_checkout_root_markers(ancestor)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn verify_manifest_dir_in(
        compiled_dir: &std::path::Path,
        runtime_dir: Option<&std::path::Path>,
        current_dir: Option<&std::path::Path>,
    ) -> Result<PathBuf, String> {
        let compiled = fs::canonicalize(compiled_dir).map_err(|err| {
            format!(
                "cannot canonicalize compiled manifest directory `{}`: {err}",
                compiled_dir.display()
            )
        })?;
        let compiled_root =
            compiled.parent().and_then(std::path::Path::parent).ok_or_else(|| {
                format!(
                    "compiled manifest directory `{}` has no repository root",
                    compiled.display()
                )
            })?;
        if let Some(runtime_raw) = runtime_dir {
            let runtime = fs::canonicalize(runtime_raw).map_err(|err| {
                format!(
                    "cannot canonicalize runtime CARGO_MANIFEST_DIR `{}`: {err}",
                    runtime_raw.display()
                )
            })?;
            if runtime != compiled {
                return Err(format!(
                    "test binary was built for manifest `{}`, not `{}`. Use a separate CARGO_TARGET_DIR per checkout or force a rebuild with `cargo clean -p symbiote-sim`.",
                    compiled.display(),
                    runtime.display(),
                ));
            }
        }
        let current_dir = current_dir.ok_or_else(|| {
            "current directory is unavailable. Change into the target checkout before running tests."
                .to_owned()
        })?;
        let canonical_dir = fs::canonicalize(current_dir).map_err(|err| {
            format!("cannot canonicalize current directory `{}`: {err}", current_dir.display())
        })?;
        if canonical_dir != compiled_root {
            if has_checkout_root_markers(&canonical_dir)? {
                return Err(format!(
                    "test binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is another checkout root. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote-sim`.",
                    compiled_root.display(),
                    compiled.display(),
                    current_dir.display(),
                ));
            }
            let marked_compiled_root =
                if has_checkout_root_markers(compiled_root)? { Some(compiled_root) } else { None };
            let inside_other_checkout = any_ancestor_has_checkout_root_markers(
                canonical_dir
                    .ancestors()
                    .take_while(|ancestor| marked_compiled_root != Some(*ancestor))
                    .skip(1),
            )?;
            if inside_other_checkout {
                return Err(format!(
                    "test binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is inside another checkout rather than at its root. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote-sim`.",
                    compiled_root.display(),
                    compiled.display(),
                    current_dir.display(),
                ));
            }
            let inside_compiled =
                marked_compiled_root.is_some_and(|root| canonical_dir.starts_with(root));
            if runtime_dir.is_none() && !inside_compiled {
                return Err(format!(
                    "test binary was built for checkout `{}` (manifest `{}`), and CARGO_MANIFEST_DIR is unset while current directory `{}` is outside any checkout. Change into the target checkout before running tests, use a separate CARGO_TARGET_DIR per checkout, or force a rebuild with `cargo clean -p symbiote-sim`.",
                    compiled_root.display(),
                    compiled.display(),
                    current_dir.display(),
                ));
            }
        }
        Ok(compiled)
    }

    fn verified_manifest_dir() -> Result<PathBuf, String> {
        let runtime = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
        let cwd = std::env::current_dir().ok();
        verify_manifest_dir_in(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            runtime.as_deref(),
            cwd.as_deref(),
        )
    }

    struct GuardTempDir(PathBuf);
    impl Drop for GuardTempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    #[test]
    fn sim_manifest_dir_guard_refuses_mismatched_runtime_and_other_or_nested_checkout()
    -> Result<(), String> {
        use std::sync::atomic::{AtomicU64, Ordering};

        static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let temp_base = fs::canonicalize(std::env::temp_dir()).map_err(|e| e.to_string())?;
        let root = temp_base.join(format!(
            "symbiote-sim-manifest-guard-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).map_err(|e| e.to_string())?;
        let _guard = GuardTempDir(root.clone());

        let fixture_root = root.join("target");
        let compiled_root = fixture_root.join("checkout-a");
        let compiled_manifest = compiled_root.join("crates/symbiote-sim");
        let compiled_subdir = compiled_root.join("apps");
        let nested_root = compiled_root.join(".worktrees/b");
        let nested_subdir = nested_root.join("crates");
        let other_dir = fixture_root.join("checkout-b");
        let other_manifest = other_dir.join("crates/symbiote-sim");
        let other_subdir = other_dir.join("crates");
        for dir in
            [&compiled_manifest, &compiled_subdir, &nested_subdir, &other_manifest, &other_subdir]
        {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        for (file, body) in [
            (compiled_root.join(".git"), "gitdir: /tmp/fake-a\n"),
            (nested_root.join(".git"), "gitdir: ../../../.git/worktrees/b\n"),
            (other_dir.join(".git"), "gitdir: /tmp/fake-b\n"),
            (compiled_subdir.join("xtask"), "not a dir\n"),
        ] {
            fs::write(file, body).map_err(|e| e.to_string())?;
        }

        let canonical_manifest = fs::canonicalize(&compiled_manifest).map_err(|e| e.to_string())?;
        let fs_root = canonical_manifest.ancestors().last().ok_or("no filesystem root")?;
        for cwd in [&compiled_root, &compiled_subdir] {
            for rt in [Some(compiled_manifest.as_path()), None] {
                assert_eq!(
                    verify_manifest_dir_in(&compiled_manifest, rt, Some(cwd)),
                    Ok(canonical_manifest.clone())
                );
            }
        }
        if !has_checkout_root_markers(fs_root)? {
            assert_eq!(
                verify_manifest_dir_in(&compiled_manifest, Some(&compiled_manifest), Some(fs_root)),
                Ok(canonical_manifest.clone())
            );
            let err = verify_manifest_dir_in(&compiled_manifest, None, Some(fs_root))
                .err()
                .ok_or("expected unset outside checkout to refuse")?;
            assert!(
                err.contains("CARGO_MANIFEST_DIR is unset") && err.contains("outside any checkout")
            );
        }
        let mismatch = verify_manifest_dir_in(&compiled_manifest, Some(&other_manifest), None)
            .err()
            .ok_or("expected mismatched runtime manifest to refuse")?;
        assert!(
            mismatch.contains("CARGO_TARGET_DIR")
                && mismatch.contains("cargo clean -p symbiote-sim")
        );
        for (bad_cwd, expected) in [
            (&other_dir, "another checkout root"),
            (&nested_root, "another checkout root"),
            (&other_subdir, "inside another checkout rather than at its root"),
            (&nested_subdir, "inside another checkout rather than at its root"),
        ] {
            for rt in [Some(compiled_manifest.as_path()), None] {
                let err = verify_manifest_dir_in(&compiled_manifest, rt, Some(bad_cwd))
                    .err()
                    .ok_or("expected foreign or nested checkout to refuse")?;
                assert!(err.contains(expected), "unexpected error: {err}");
            }
        }
        let missing_dir = fixture_root.join("missing-cwd");
        for (rt, cwd) in [
            (Some(compiled_manifest.as_path()), None),
            (Some(compiled_manifest.as_path()), Some(missing_dir.as_path())),
            (None, None),
        ] {
            assert!(verify_manifest_dir_in(&compiled_manifest, rt, cwd).is_err());
        }
        #[cfg(unix)]
        {
            let broken_subdir = compiled_root.join("broken/sub");
            fs::create_dir_all(compiled_root.join("broken/xtask")).map_err(|e| e.to_string())?;
            fs::create_dir_all(&broken_subdir).map_err(|e| e.to_string())?;
            std::os::unix::fs::symlink("Cargo.toml", compiled_root.join("broken/xtask/Cargo.toml"))
                .map_err(|e| e.to_string())?;
            let err = verify_manifest_dir_in(&compiled_manifest, None, Some(&broken_subdir))
                .err()
                .ok_or("expected marker I/O error to refuse fail-closed")?;
            assert!(err.contains("cannot inspect checkout marker"));
        }
        Ok(())
    }

    #[test]
    fn live_repository_plan_yaml_executes_without_context_explosion_across_capacities() {
        let manifest_dir = verified_manifest_dir();
        assert!(manifest_dir.is_ok(), "unexpected manifest mismatch: {manifest_dir:?}");
        let Ok(manifest_dir) = manifest_dir else {
            return;
        };
        let plan_path = manifest_dir.join("../../plan.yaml");
        let raw_yaml = fs::read_to_string(&plan_path);
        assert!(raw_yaml.is_ok(), "failed to read live plan.yaml: {raw_yaml:?}");
        if let Ok(raw) = raw_yaml {
            let plan_yaml = PlanYaml::try_new(raw);
            assert!(plan_yaml.is_ok());
            if let Ok(yaml) = plan_yaml {
                let graph = parse_plan_yaml(&yaml);
                assert!(graph.is_ok(), "failed to parse live plan.yaml: {graph:?}");
                if let Ok(dag) = graph {
                    assert!(dag.len() >= 40);
                    let within_budget = dag.compiled_budget().is_some();
                    match dag.compile(PlanFilter::All) {
                        Ok(compiled) => {
                            assert!(
                                within_budget,
                                "compile succeeded when compiled_budget() returned None"
                            );
                            let synth = compiled.bindings().len() - compiled.task_order().len();
                            if 1 + dag.len() + synth <= symbiote_context::MAX_CONTEXT_ITEMS {
                                let transitive_w1 =
                                    assert_plan_scales_across_capacities(&dag, 1, 303);
                                assert!(transitive_w1 > 0);
                            }
                        }
                        Err(
                            err @ (symbiote_plan::CompileError::PlaceLimitExceeded { .. }
                            | symbiote_plan::CompileError::TransitionLimitExceeded { .. }
                            | symbiote_plan::CompileError::InputPortLimitExceeded { .. }
                            | symbiote_plan::CompileError::OutputPortLimitExceeded { .. }),
                        ) => {
                            assert!(
                                !within_budget,
                                "unexpected capacity failure when compiled_budget() succeeded: {err:?}"
                            );
                        }
                        Err(
                            err @ (symbiote_plan::CompileError::EmptySubgraph { .. }
                            | symbiote_plan::CompileError::Transition(_)
                            | symbiote_plan::CompileError::PetriNet(_)
                            | symbiote_plan::CompileError::WorkflowNet(_)),
                        ) => {
                            assert_eq!(
                                format!("unexpected live plan.yaml compile failure: {err:?}"),
                                ""
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn wiring_oracle_rejects_reversed_plan_join_input_port_order() {
        let yaml = "\
tasks:
- id: T-LEFT
  title: Left leaf
  status: pending
- id: T-RIGHT
  title: Right leaf
  status: pending
";
        let parsed = yaml.parse::<symbiote_plan::TaskGraph>();
        assert!(parsed.is_ok());
        if let Ok(graph) = parsed {
            let compiled = graph.compile(PlanFilter::All);
            assert!(compiled.is_ok());
            if let Ok(compiled) = compiled {
                assert!(compiled.has_plan_join());
                let expected_leaves = super::super::expected_plan_leaves(&graph);
                assert!(super::super::verify_compiled_plan_wiring(
                    compiled.workflow(),
                    &compiled,
                    &expected_leaves,
                ));
                // Reversing the graph-derived leaf order fails even when binding and ports agree.
                let mut reversed_expected = expected_leaves.clone();
                reversed_expected.reverse();
                assert!(!super::super::verify_compiled_plan_wiring(
                    compiled.workflow(),
                    &compiled,
                    &reversed_expected,
                ));

                let join_info = compiled
                    .bindings()
                    .values()
                    .find(|b| b.kind() == symbiote_plan::PlanStepKind::PlanJoin)
                    .map(|b| (b.transition_id(), b.capability_id()));
                assert!(join_info.is_some());
                if let Some((join_tr_id, join_cap)) = join_info {
                    let net = compiled.workflow().net();
                    let mut mutated_transitions = Vec::new();
                    for tr in net.transitions() {
                        if tr.id() == join_tr_id {
                            let mut reversed_inputs = tr.inputs().to_vec();
                            reversed_inputs.reverse();
                            let rebuilt = symbiote_petri::Transition::try_atomic(
                                tr.id(),
                                reversed_inputs,
                                tr.outputs().to_vec(),
                                join_cap,
                            );
                            assert!(rebuilt.is_ok());
                            if let Ok(rebuilt) = rebuilt {
                                mutated_transitions.push(rebuilt);
                            }
                        } else {
                            mutated_transitions.push(tr.clone());
                        }
                    }
                    let mutated_net = symbiote_petri::PetriNet::try_new(
                        net.places().to_vec(),
                        mutated_transitions,
                    );
                    assert!(mutated_net.is_ok());
                    if let Ok(mutated_net) = mutated_net {
                        let mutated_wf = symbiote_petri::WorkflowNet::try_new(
                            mutated_net,
                            compiled.workflow().entry(),
                            compiled.workflow().exit(),
                            Vec::new(),
                        );
                        assert!(mutated_wf.is_ok());
                        if let Ok(mutated_wf) = mutated_wf {
                            // Port-only mismatch: binding matches expected_leaves, ports are reversed.
                            assert!(!super::super::verify_compiled_plan_wiring(
                                &mutated_wf,
                                &compiled,
                                &expected_leaves,
                            ));
                            // Pure binding-only mismatch: mutated_wf ports match reversed_expected,
                            // so ONLY join.depends_on() disagrees with reversed_expected.
                            assert!(!super::super::verify_compiled_plan_wiring(
                                &mutated_wf,
                                &compiled,
                                &reversed_expected,
                            ));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn round_trip_equality_detects_single_field_title_mutation() {
        let graph = super::super::generate_random_task_graph(7);
        assert!(graph.is_some());
        if let Some(original) = graph {
            let yaml = super::super::render_task_graph_yaml(&original, 7);
            let parsed: Result<symbiote_plan::TaskGraph, _> = yaml.parse();
            assert_eq!(parsed.as_ref().ok(), Some(&original));

            let mutated = yaml.replacen("Plan task 0", "Mutated task 0", 1);
            assert_ne!(mutated, yaml);
            let mutated_parsed: Result<symbiote_plan::TaskGraph, _> = mutated.parse();
            assert!(mutated_parsed.as_ref().is_ok_and(|g| g != &original));
        }
    }

    #[test]
    fn round_trips_null_tokens_and_unicode_line_separators_across_all_fields() {
        use core::str::FromStr as _;
        use symbiote_plan::{
            PlanTask, TaskAssignee, TaskBranch, TaskDescription, TaskGraph, TaskId, TaskStatus,
            TaskTitle, TaskWorktreePath,
        };

        let built = (|| -> Option<TaskGraph> {
            let id_null = TaskId::from_str("null").ok()?;
            let id_title_null = TaskId::from_str("Null").ok()?;
            let id_upper_null = TaskId::from_str("NULL").ok()?;

            let t1 = PlanTask::new(
                id_null.clone(),
                TaskTitle::from_str("null").ok()?,
                TaskStatus::Pending,
            )
            .with_description(
                TaskDescription::from_str("a\u{0085}b\u{2028}c\u{2029}d\r\ne\tf\\\"q").ok()?,
            )
            .with_git_branch(TaskBranch::from_str("null").ok()?)
            .with_git_worktree_path(TaskWorktreePath::from_str("~").ok()?)
            .with_assignee(TaskAssignee::from_str("NULL").ok()?);

            let t2 = PlanTask::new(
                id_title_null.clone(),
                TaskTitle::from_str("feat: build # ok").ok()?,
                TaskStatus::Active,
            )
            .with_description(TaskDescription::from_str("null").ok()?)
            .with_depends_on(vec![id_null.clone()])
            .with_git_branch(TaskBranch::from_str("Null").ok()?)
            .with_git_worktree_path(TaskWorktreePath::from_str("NULL").ok()?)
            .with_assignee(TaskAssignee::from_str("~").ok()?);

            let t3 =
                PlanTask::new(id_upper_null, TaskTitle::from_str("~").ok()?, TaskStatus::Error)
                    .with_description(TaskDescription::from_str("line1\rline2").ok()?)
                    .with_depends_on(vec![id_null, id_title_null])
                    .with_git_branch(TaskBranch::from_str("feat: a # b").ok()?)
                    .with_git_worktree_path(TaskWorktreePath::from_str("wt/a: b").ok()?)
                    .with_assignee(TaskAssignee::from_str("user: 1").ok()?);

            TaskGraph::try_new(vec![t1, t2, t3]).ok()
        })();

        assert!(built.is_some());
        if let Some(original) = built {
            for seed in 0u64..32 {
                let yaml = super::super::render_task_graph_yaml(&original, seed);
                let parsed: Result<TaskGraph, _> = yaml.parse();
                assert_eq!(
                    parsed.as_ref().ok(),
                    Some(&original),
                    "round-trip failed for seed {seed}: {parsed:?}\n{yaml}"
                );
            }
        }
        let mut rendered_lead = String::new();
        let mut lead_rng = crate::rng::SimRng::from_u64(1);
        super::super::render_task_description(
            &mut rendered_lead,
            " leading\nline2",
            0,
            &mut lead_rng,
        );
        assert!(rendered_lead.contains("description: |2\n"));

        let mut rendered_sep = String::new();
        super::super::render_task_description(
            &mut rendered_sep,
            "line1\u{2028}line2",
            0,
            &mut lead_rng,
        );
        assert!(rendered_sep.contains("description: \"line1\\u2028line2\""));

        if let Some(graph) = super::super::generate_random_task_graph(1)
            && let Ok(compiled) = graph.compile(PlanFilter::All)
        {
            let opts = super::super::PlanRunOptions {
                seed: 1,
                capacity: Capacity::const_new::<1>(),
                profile: FaultProfile::clean(),
                hostile_pct: Percent::ZERO,
                clean: true,
                task_outputs: 1,
                max_ticks: 1,
            };
            assert_eq!(
                super::super::execute_compiled_plan(&compiled, &CausalFifoRanker, &opts).err(),
                Some(crate::scenario::SimError::TickBudgetExceeded { limit: 1 })
            );
        }
    }
}

mod render_task_graph_yaml {
    use core::str::FromStr as _;

    use symbiote_plan::{
        PlanTask, TaskAssignee, TaskBranch, TaskDescription, TaskGraph, TaskId, TaskStatus,
        TaskTitle, TaskWorktreePath,
    };

    #[test]
    fn escapes_all_forbidden_yaml_control_characters_for_exact_round_trip() {
        let built = (|| -> Option<TaskGraph> {
            let id = TaskId::from_str("T-CTRL").ok()?;
            let title = TaskTitle::from_str("Control title").ok()?;
            // Description exercising every forbidden YAML 1.2 control range:
            // C0 (0x00..=0x08, 0x0B, 0x0C, 0x0E..=0x1F), DEL (0x7F),
            // C1 (U+0080..=U+009F including U+0085), and U+2028/U+2029.
            let desc = TaskDescription::from_str(
                "a\x00b\x08c\x0bd\x0ce\x0ef\x1fg\x7fh\u{0080}i\u{0085}j\u{009f}k\u{2028}l\u{2029}m",
            )
            .ok()?;
            let branch = TaskBranch::from_str("feat/ctrl").ok()?;
            let wt = TaskWorktreePath::from_str("wt/ctrl").ok()?;
            let assignee = TaskAssignee::from_str("user").ok()?;
            let task = PlanTask::new(id, title, TaskStatus::Pending)
                .with_description(desc)
                .with_git_branch(branch)
                .with_git_worktree_path(wt)
                .with_assignee(assignee);
            TaskGraph::try_new(vec![task]).ok()
        })();

        assert!(built.is_some(), "failed to construct control-char TaskGraph fixture");
        let Some(original) = built else {
            return;
        };
        for seed in 0u64..32 {
            let yaml = super::super::render_task_graph_yaml(&original, seed);
            assert!(yaml.contains("\\u0000"), "seed {seed} missing \\u0000 escape:\n{yaml}");
            assert!(yaml.contains("\\u000B"), "seed {seed} missing \\u000B escape:\n{yaml}");
            assert!(yaml.contains("\\u000C"), "seed {seed} missing \\u000C escape:\n{yaml}");
            assert!(yaml.contains("\\u001F"), "seed {seed} missing \\u001F escape:\n{yaml}");
            assert!(yaml.contains("\\u007F"), "seed {seed} missing \\u007F escape:\n{yaml}");
            assert!(yaml.contains("\\u0080"), "seed {seed} missing \\u0080 escape:\n{yaml}");
            assert!(yaml.contains("\\u0085"), "seed {seed} missing \\u0085 escape:\n{yaml}");
            assert!(yaml.contains("\\u009F"), "seed {seed} missing \\u009F escape:\n{yaml}");
            assert!(yaml.contains("\\u2028"), "seed {seed} missing \\u2028 escape:\n{yaml}");
            assert!(yaml.contains("\\u2029"), "seed {seed} missing \\u2029 escape:\n{yaml}");
            let parsed: Result<TaskGraph, _> = yaml.parse();
            assert_eq!(
                parsed.as_ref().ok(),
                Some(&original),
                "round-trip failed for seed {seed}: {parsed:?}\n{yaml}"
            );
        }

        // Also exercise title & plain-scalar defensive guards directly for control chars.
        assert!(!super::super::is_safe_plain_scalar("raw\x0cctrl"));
        let mut rng = crate::rng::SimRng::from_u64(0);
        for idx in 0..8 {
            let mut rendered = String::new();
            super::super::render_task_title(&mut rendered, "raw\x0cctrl", idx, &mut rng);
            assert!(
                rendered.contains("\\u000C"),
                "title renderer must escape control char for idx {idx}: {rendered}"
            );
        }
    }

    #[test]
    fn compile_random_plan_subgraph_falls_back_to_all_when_filtered_subgraph_is_empty() {
        let Ok(id) = TaskId::from_str("T-DONE") else {
            return;
        };
        let Ok(title) = TaskTitle::from_str("Already completed task") else {
            return;
        };
        let Ok(graph) = TaskGraph::try_new(vec![PlanTask::new(id, title, TaskStatus::Completed)])
        else {
            return;
        };
        for seed in 0u64..16 {
            let mut rng = crate::rng::SimRng::from_u64(seed);
            let compiled = super::super::compile_random_plan_subgraph(&graph, &mut rng);
            assert!(
                compiled.is_ok(),
                "seed {seed} should fall back to PlanFilter::All: {compiled:?}"
            );
            if let Ok((filter, plan)) = compiled {
                assert_eq!(filter, super::PlanFilter::All);
                assert_eq!(plan.task_order().len(), 1);
            }
        }
        assert_eq!(
            super::super::resolve_plan_compile_result(
                &graph,
                super::PlanFilter::All,
                Err(symbiote_plan::CompileError::PlaceLimitExceeded { required: 10, max: 5 }),
            ),
            Err(crate::scenario::SimError::Oracle(crate::oracle::OracleError::StateMismatch {
                field: "plan_compile",
            }))
        );
    }
}
