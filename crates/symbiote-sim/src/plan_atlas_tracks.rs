//! Grammar-aware YAML round-tripper, hostile YAML classifier, structured
//! plan-DAG exact `Context` oracle, and Atlas combinator/catalog/routing/SDLC
//! pattern DST tracks.

use core::fmt::Write as _;
use core::str::FromStr;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::{
    ActionExecutionPlan, CapabilityClass, CombinatorError, InMemoryPatternCatalog, ModelName,
    ModelRoute, NativeOperation, Pattern, PatternCatalog, PatternId, PatternVersion,
    ProviderFamily, RoutingPolicy, StepLabel, TokenBudget, WorkflowAction, WorkflowCostSummary,
    builtin_sdlc_patterns, composite_step, fan_out_join, guarded_branch,
    register_builtin_sdlc_patterns, sequence, with_terminal_branch,
};
use symbiote_context::ContextStore;
use symbiote_kernel::SessionId;
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_plan::{
    PlanFilter, PlanStepKind, PlanTask, PlanYaml, TaskAssignee, TaskBranch, TaskDescription,
    TaskGraph, TaskId, TaskStatus, TaskTitle, TaskWorktreePath, parse_plan_yaml,
};
use symbiote_runtime::{Coordinator, DeterministicEnv, TickOutcome};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::{
    check_no_stranded_jobs, check_worker_ownership_on_completion,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, all_true, finish_oracle, load_snapshot_for_sim, record_check,
    start_session_with_retries, step_sim_worker_or_halt, step_tick_with_store_parity,
};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Verification counters returned by [`run_plan_grammar_and_hostile_yaml_track`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanGrammarReport {
    /// Seed driving grammar YAML generation and hostile mutations.
    pub seed: SimSeed,
    /// Valid grammar-rendered `plan.yaml` documents round-tripped identically.
    pub valid_round_trips: usize,
    /// Hostile `plan.yaml` documents rejected fail-closed with deterministic diagnostics.
    pub hostile_rejections: usize,
}

/// Verification counters returned by [`run_plan_dag_context_oracle_track`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanDagOracleReport {
    /// Seed driving structured DAG topology generation and execution.
    pub seed: SimSeed,
    /// Topology shapes verified for permutation invariance, filter model, and budget parity.
    pub topologies_verified: usize,
    /// `Coordinator` sessions matched against the exact independent DAG lineage `Context` oracle.
    pub exact_context_runs_verified: usize,
    /// Randomized causal linearizations passed across executed plans.
    pub confluence_trials_passed: usize,
}

/// Verification counters returned by [`run_atlas_combinator_and_routing_track`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasRoutingReport {
    /// Seed driving Atlas combinator, catalog, routing, and SDLC verification.
    pub seed: SimSeed,
    /// Combinator error-boundary rejections confirmed fail-closed.
    pub combinator_rejections: usize,
    /// Multi-version `PatternCatalog` lookups matched against the `BTreeMap` reference model.
    pub catalog_checks_verified: usize,
    /// `WorkflowAction` routing and cost-summary identities verified.
    pub actions_verified: usize,
    /// Built-in SDLC patterns registered and cost-summarized cleanly.
    pub sdlc_patterns_verified: usize,
}

fn escape_dq(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn render_grammar_scalar(raw: &str, rng: &mut SimRng) -> String {
    if raw.contains('\n') {
        return format!("\"{}\"", escape_dq(raw));
    }
    match rng.next_usize_below(3) {
        0 => format!("'{}'", raw.replace('\'', "''")),
        1 => format!("\"{}\"", escape_dq(raw)),
        _ => {
            let safe_plain = all_true(&[
                !raw.is_empty(),
                !raw.starts_with([
                    '\'', '"', '|', '>', '[', ']', '{', '}', ',', '&', '*', '!', '?', '-', ':',
                    '#', '%', '@', '`',
                ]),
                !raw.contains(": "),
                !raw.contains(" #"),
                !raw.contains('\\'),
                !raw.contains('\t'),
                !raw.ends_with(':'),
                !matches!(raw, "~" | "null" | "Null" | "NULL"),
            ]);
            if safe_plain { raw.to_owned() } else { format!("\"{}\"", escape_dq(raw)) }
        }
    }
}

fn render_grammar_yaml(graph: &TaskGraph, rng: &mut SimRng) -> String {
    let nl = if rng.chance_percent(35) { "\r\n" } else { "\n" };
    let mut out = String::new();
    if rng.chance_percent(30) {
        out.push('\u{feff}');
    }
    if rng.chance_percent(50) {
        let _ = write!(out, "---{nl}");
    }
    let _ = write!(out, "# grammar-aware plan.yaml{nl}");
    let _ = write!(out, "tasks:{nl}");
    for task in graph.tasks() {
        let _ = write!(out, "  - id: {}{nl}", render_grammar_scalar(task.id().as_str(), rng));
        let _ = write!(out, "    title: {}{nl}", render_grammar_scalar(task.title().as_str(), rng));
        let _ = write!(out, "    status: {}{nl}", task.status().as_str());
        if let Some(desc) = task.description() {
            if desc.as_str().contains('\n') && rng.chance_percent(50) {
                let _ = write!(out, "    description: |-{nl}");
                for line in desc.as_str().split('\n') {
                    let _ = write!(out, "      {line}{nl}");
                }
            } else {
                let _ = write!(
                    out,
                    "    description: {}{nl}",
                    render_grammar_scalar(desc.as_str(), rng)
                );
            }
        }
        if !task.depends_on().is_empty() {
            match rng.next_usize_below(3) {
                0 => {
                    let items: Vec<String> = task
                        .depends_on()
                        .iter()
                        .map(|d| render_grammar_scalar(d.as_str(), rng))
                        .collect();
                    let trailing = if rng.chance_percent(50) { "," } else { "" };
                    let _ = write!(out, "    depends_on: [{}{trailing}]{nl}", items.join(", "));
                }
                1 => {
                    let items: Vec<String> = task
                        .depends_on()
                        .iter()
                        .map(|d| render_grammar_scalar(d.as_str(), rng))
                        .collect();
                    let _ = write!(out, "    depends_on:{nl}      [{}]{nl}", items.join(", "));
                }
                _ => {
                    let _ = write!(out, "    depends_on:{nl}");
                    for dep in task.depends_on() {
                        let _ =
                            write!(out, "      - {}{nl}", render_grammar_scalar(dep.as_str(), rng));
                    }
                }
            }
        }
        if let Some(br) = task.git_branch() {
            let _ = write!(out, "    git_branch: {}{nl}", render_grammar_scalar(br.as_str(), rng));
        }
        if let Some(wt) = task.git_worktree_path() {
            let _ = write!(
                out,
                "    git_worktree_path: {}{nl}",
                render_grammar_scalar(wt.as_str(), rng)
            );
        }
        if let Some(a) = task.assignee() {
            let _ = write!(out, "    assignee: {}{nl}", render_grammar_scalar(a.as_str(), rng));
        }
    }
    if rng.chance_percent(50) {
        let _ = write!(out, "...{nl}");
    }
    out
}

fn build_adversarial_valid_graph(rng: &mut SimRng) -> Option<TaskGraph> {
    let tricky_titles = [
        "Fix: colon and # hash",
        "Quote 'single' and \"double\"",
        "Handle [brackets] & {braces}",
        "Leading ~ tilde and * star!",
        "Plain task title",
    ];
    let count = 2 + rng.next_usize_below(5);
    let statuses =
        [TaskStatus::Pending, TaskStatus::Active, TaskStatus::Completed, TaskStatus::Error];
    let tasks: Option<Vec<PlanTask>> = (0..count)
        .map(|idx| {
            let raw_title = tricky_titles[rng.next_usize_below(tricky_titles.len())];
            let status = statuses[rng.next_usize_below(statuses.len())];
            let deps: Vec<TaskId> = (0..idx)
                .filter(|_| rng.chance_percent(45))
                .filter_map(|prev| TaskId::from_str(&format!("G-{prev:02}")).ok())
                .collect();
            let desc = rng.chance_percent(60).then(|| {
                if rng.chance_percent(50) {
                    format!("line one {idx}\t\\escaped\nline two: # note — café → ok")
                } else {
                    format!("single line desc {idx}: unicode café")
                }
            });
            let br = rng.chance_percent(40).then(|| format!("dkubb/add/g-{idx}"));
            let wt = rng.chance_percent(40).then(|| format!("wt/g-{idx}"));
            let assignee = rng.chance_percent(40).then(|| format!("agent-{idx}"));
            TaskId::from_str(&format!("G-{idx:02}"))
                .ok()
                .zip(TaskTitle::from_str(&format!("{raw_title} {idx}")).ok())
                .map(|(id, title)| {
                    let mut task = PlanTask::new(id, title, status).with_depends_on(deps);
                    if let Some(d) = desc.and_then(|s| TaskDescription::from_str(&s).ok()) {
                        task = task.with_description(d);
                    }
                    if let Some(b) = br.and_then(|s| TaskBranch::from_str(&s).ok()) {
                        task = task.with_git_branch(b);
                    }
                    if let Some(w) = wt.and_then(|s| TaskWorktreePath::from_str(&s).ok()) {
                        task = task.with_git_worktree_path(w);
                    }
                    if let Some(a) = assignee.and_then(|s| TaskAssignee::from_str(&s).ok()) {
                        task = task.with_assignee(a);
                    }
                    task
                })
        })
        .collect();
    tasks.and_then(|list| TaskGraph::try_new(list).ok())
}

/// Run the grammar-aware YAML round-tripper and hostile YAML classifier track.
///
/// # Errors
///
/// Returns [`SimError`] if any valid grammar YAML fails exact round-trip or any
/// hostile YAML document fails to reject deterministically.
pub fn run_plan_grammar_and_hostile_yaml_track(seed: u64) -> Result<PlanGrammarReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x6a09_e667_bb67_ae85);
    let mut failure = None;
    let mut valid_round_trips = 0usize;
    for _ in 0..4 {
        let round_trip_ok = build_adversarial_valid_graph(&mut rng).is_some_and(|graph| {
            let yaml = render_grammar_yaml(&graph, &mut rng);
            let parsed =
                PlanYaml::try_new(yaml.clone()).ok().and_then(|y| parse_plan_yaml(&y).ok());
            let reparsed = TaskGraph::from_str(&yaml).ok();
            all_true(&[parsed.as_ref() == Some(&graph), reparsed.as_ref() == Some(&graph)])
        });
        record_check(&mut failure, round_trip_ok, "plan_grammar_round_trip");
        valid_round_trips += 1;
    }

    let hostile_docs = [
        "",
        "tasks:\n  - id: A\n    title: One\n    status: pending\ntasks:\n  - id: B\n    title: Two\n    status: pending\n",
        "tasks:\n  - id: A\n    title: One\n    status: pending\n  - id: A\n    title: Dup\n    status: pending\n",
        "tasks:\n  - id: A\n    title: One\n    status: pending\n    depends_on: [B]\n  - id: B\n    title: Two\n    status: pending\n    depends_on: [A]\n",
        "tasks:\n  - id: A\n    title: One\n    status: pending\n    depends_on: [MISSING]\n",
        "tasks:\n  - id: A\n    title: One\n    status: bogus_status\n",
        "tasks:\n\t- id: A\n    title: Tab\n    status: pending\n",
        "tasks:\n  - id: A\n    title: \"unterminated\n    status: pending\n",
        "tasks:\n  - id: A\n    title: 'unterminated\n    status: pending\n",
        "tasks:\n  - id: A\n    title: BadFlow\n    status: pending\n    depends_on: [X, Y\n",
        "not_tasks: []\n",
        "tasks:\n  - id: A\n    title: SelfDep\n    status: pending\n    depends_on: [A]\n",
    ];
    let mut hostile_rejections = 0usize;
    for raw in hostile_docs {
        let e1 = TaskGraph::from_str(raw).err();
        let e2 = TaskGraph::from_str(raw).err();
        let ok = e1
            .is_some_and(|err| all_true(&[e2.as_ref() == Some(&err), !err.to_string().is_empty()]));
        record_check(&mut failure, ok, "plan_hostile_reject_deterministic");
        hostile_rejections += 1;
    }

    let empty_ok = TaskGraph::from_str("tasks: []\n").is_ok_and(|empty_graph| {
        all_true(&[empty_graph.is_empty(), empty_graph.compile(PlanFilter::All).is_err()])
    });
    record_check(&mut failure, empty_ok, "plan_empty_graph_compile_refused");

    finish_oracle(failure).map(|()| PlanGrammarReport {
        seed: SimSeed(seed),
        valid_round_trips,
        hostile_rejections,
    })
}

fn build_topology_tasks(kind: usize, rng: &mut SimRng) -> Option<Vec<PlanTask>> {
    let mk = |idx: usize, status: TaskStatus, deps: Vec<usize>| -> Option<PlanTask> {
        let dep_ids: Vec<TaskId> =
            deps.into_iter().filter_map(|d| TaskId::from_str(&format!("D-{d:02}")).ok()).collect();
        TaskId::from_str(&format!("D-{idx:02}"))
            .ok()
            .zip(TaskTitle::from_str(&format!("Dag task {idx}")).ok())
            .map(|(id, title)| PlanTask::new(id, title, status).with_depends_on(dep_ids))
    };
    let st = |rng: &mut SimRng, force_pending: bool| -> TaskStatus {
        if force_pending {
            TaskStatus::Pending
        } else {
            match rng.next_usize_below(4) {
                0 | 1 => TaskStatus::Pending,
                2 => TaskStatus::Active,
                _ => TaskStatus::Completed,
            }
        }
    };
    match kind {
        // Chain: 0 -> 1 -> 2 -> 3
        0 => (0..4)
            .map(|i| mk(i, st(rng, i == 0), if i == 0 { vec![] } else { vec![i - 1] }))
            .collect(),
        // Diamond: 0 -> {1, 2} -> 3
        1 => vec![
            mk(0, TaskStatus::Pending, vec![]),
            mk(1, TaskStatus::Pending, vec![0]),
            mk(2, TaskStatus::Pending, vec![0]),
            mk(3, TaskStatus::Pending, vec![1, 2]),
        ]
        .into_iter()
        .collect(),
        // Wide disconnected multi-root / multi-leaf (forces PlanFork + PlanJoin)
        2 => (0..4).map(|i| mk(i, TaskStatus::Pending, vec![])).collect(),
        // Bipartite: {0, 1} -> {2, 3}
        _ => vec![
            mk(0, TaskStatus::Pending, vec![]),
            mk(1, TaskStatus::Pending, vec![]),
            mk(2, TaskStatus::Pending, vec![0, 1]),
            mk(3, TaskStatus::Pending, vec![0, 1]),
        ]
        .into_iter()
        .collect(),
    }
}

fn ref_filter_ids(graph: &TaskGraph, filter: PlanFilter) -> BTreeSet<TaskId> {
    match filter {
        PlanFilter::All => graph.tasks().iter().map(|t| t.id().clone()).collect(),
        PlanFilter::Runnable | PlanFilter::PendingOnly => {
            let allow_active = filter == PlanFilter::Runnable;
            let completed: BTreeSet<TaskId> = graph
                .tasks()
                .iter()
                .filter(|t| t.status() == TaskStatus::Completed)
                .map(|t| t.id().clone())
                .collect();
            let mut selected = BTreeSet::new();
            for task in graph.tasks() {
                let allowed = task.status() == TaskStatus::Pending
                    || (allow_active && task.status() == TaskStatus::Active);
                let ok = allowed
                    && task
                        .depends_on()
                        .iter()
                        .all(|d| completed.contains(d) || selected.contains(d));
                if ok {
                    let _ = selected.insert(task.id().clone());
                }
            }
            selected
        }
    }
}

fn ref_context_join_strings(branches: &[Vec<String>]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(first) = branches.first() {
        let mut prefix = first.len();
        for branch in &branches[1..] {
            let lcp = first.iter().zip(branch.iter()).take_while(|(a, b)| a == b).count();
            prefix = prefix.min(lcp);
        }
        out.extend_from_slice(&first[..prefix]);
        for branch in branches {
            out.extend_from_slice(&branch[prefix..]);
        }
    }
    out
}

/// Independent reference computation of the exact root exit `Context` produced
/// by compiling and executing `filtered` with per-task output delta `task:<id>`
/// and synthetic fork/join deltas `fork`/`join`.
fn compute_exact_dag_exit_context(filtered: &TaskGraph) -> Vec<String> {
    let tasks = filtered.tasks();
    let has_fork = tasks.iter().filter(|t| t.depends_on().is_empty()).count() > 1;
    let depended_on: BTreeSet<&TaskId> = tasks.iter().flat_map(|t| t.depends_on().iter()).collect();
    let leaves: Vec<&TaskId> =
        tasks.iter().map(PlanTask::id).filter(|id| !depended_on.contains(id)).collect();
    let has_join = leaves.len() > 1;

    let mut root_ctx = vec!["plan-init".to_owned()];
    if has_fork {
        root_ctx.push("plan-fork".to_owned());
    }

    let mut task_outputs: BTreeMap<TaskId, Vec<String>> = BTreeMap::new();
    for task in tasks {
        let mut input = if task.depends_on().is_empty() {
            root_ctx.clone()
        } else {
            let dep_ctxs: Vec<Vec<String>> =
                task.depends_on().iter().filter_map(|dep| task_outputs.get(dep).cloned()).collect();
            ref_context_join_strings(&dep_ctxs)
        };
        input.push(format!("task:{}", task.id().as_str()));
        drop(task_outputs.insert(task.id().clone(), input));
    }

    let leaf_ctxs: Vec<Vec<String>> =
        leaves.iter().filter_map(|id| task_outputs.get(*id).cloned()).collect();
    let mut exit_ctx = ref_context_join_strings(&leaf_ctxs);
    if has_join {
        exit_ctx.push("plan-join".to_owned());
    }
    exit_ctx
}

fn execute_compiled_plan_exact(
    compiled: &symbiote_plan::CompiledPlan,
    seed: u64,
    capacity: Capacity,
    profile: FaultProfile,
    failure: &mut Option<&'static str>,
) -> (Vec<String>, usize) {
    let mut worker = SimWorker::new(SimSeed(seed), profile);
    for (&cap_id, binding) in compiled.bindings() {
        let delta = match binding.kind() {
            PlanStepKind::PlanFork => "plan-fork".to_owned(),
            PlanStepKind::PlanJoin => "plan-join".to_owned(),
            PlanStepKind::Task => {
                binding.task().map_or_default(|t| format!("task:{}", t.task_id().as_str()))
            }
            PlanStepKind::Gate => {
                binding.gate().map_or_default(|g| format!("gate:{}", g.task_id().as_str()))
            }
            PlanStepKind::GatePass => binding
                .gate_pass()
                .map_or_default(|p| format!("gate-pass:{}", p.task_id().as_str())),
        };
        let _ = worker.register_capability(cap_id, CapabilityBehavior::ok(delta));
    }
    let store = FaultyEventLogStore::new(SimSeed(seed ^ 0x1122_3344), profile.store_fault_pct);
    let mut coord = Coordinator::new(
        store,
        InMemoryPatternCatalog::new(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, CausalFifoRanker),
        ContextStore::new(),
    );
    let mut store_faults = 0usize;
    let started = start_session_with_retries(
        &mut coord,
        SessionId::const_new::<1>(),
        compiled.workflow().clone(),
        sim_context!("plan-init"),
        GuardTag::const_new::<1>(),
        capacity,
        &mut store_faults,
    );
    record_check(failure, started.is_ok(), "plan_dag_start_session");

    let mut ticks = 0usize;
    let mut result = None;
    for _ in 0..1024 {
        let step_res =
            step_tick_with_store_parity(&mut coord, capacity, &mut ticks, &mut store_faults);
        record_check(failure, step_res.is_ok(), "plan_dag_step");
        let Some(outcome) = step_res.ok().flatten() else {
            continue;
        };
        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                record_check(
                    failure,
                    all_true(&[
                        check_no_stranded_jobs(coord.view()).is_ok(),
                        check_worker_ownership_on_completion(coord.worker(), coord.view()).is_ok(),
                    ]),
                    "plan_dag_completion_oracles",
                );
                let trials = load_snapshot_for_sim(coord.store())
                    .ok()
                    .and_then(|snap| {
                        verify_replay_confluence_with_contexts(
                            &snap,
                            coord.contexts(),
                            seed ^ 0x9988_7766,
                            4,
                        )
                        .ok()
                    })
                    .map_or(0, |conf| conf.trials_passed);
                record_check(failure, trials == 4, "plan_dag_confluence");
                let items = exit_tokens
                    .first()
                    .and_then(|t| coord.contexts().get(*t.data()))
                    .map_or_default(|c| c.items().to_vec());
                result = Some((items, trials));
                break;
            }
            TickOutcome::Progressed(_)
            | TickOutcome::ReportRefused { .. }
            | TickOutcome::ReportDropped { .. }
            | TickOutcome::Stuck(_) => {}
            TickOutcome::Blocked(_) | TickOutcome::Idle => {
                record_check(
                    failure,
                    step_sim_worker_or_halt(coord.worker_mut(), outcome.kind()).is_ok(),
                    "plan_dag_worker_step",
                );
            }
        }
    }
    record_check(failure, result.is_some(), "plan_dag_completed");
    result.unwrap_or_default()
}

/// Run the structured plan-DAG topology and exact independent `Context` oracle track.
///
/// # Errors
///
/// Returns [`SimError`] if permutation invariance, filter model, budget parity,
/// exact exit `Context` oracle, or replay confluence fail.
pub fn run_plan_dag_context_oracle_track(seed: u64) -> Result<PlanDagOracleReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x3c6e_f372_fe94_f82b);
    let mut failure = None;
    let mut topologies_verified = 0usize;
    let mut exact_context_runs_verified = 0usize;
    let mut confluence_trials_passed = 0usize;

    for kind in 0..4usize {
        let built = build_topology_tasks(kind, &mut rng)
            .and_then(|tasks| TaskGraph::try_new(tasks.clone()).ok().map(|graph| (tasks, graph)));
        record_check(&mut failure, built.is_some(), "plan_dag_build");
        let _ = built.map(|(mut shuffled, graph)| {
            rng.shuffle(&mut shuffled);
            let perm_graph = TaskGraph::try_new(shuffled).ok();
            record_check(
                &mut failure,
                perm_graph.as_ref() == Some(&graph),
                "plan_dag_permutation_invariance",
            );

            for filter in [PlanFilter::All, PlanFilter::PendingOnly, PlanFilter::Runnable] {
                let filtered = graph.filter(filter);
                let actual_ids: BTreeSet<TaskId> =
                    filtered.tasks().iter().map(|t| t.id().clone()).collect();
                record_check(
                    &mut failure,
                    actual_ids == ref_filter_ids(&graph, filter),
                    "plan_dag_filter_model",
                );
                let compiled_opt = graph.compile(filter).ok();
                record_check(
                    &mut failure,
                    all_true(&[filtered.compiled_budget().is_some(), compiled_opt.is_some()]),
                    "plan_dag_budget_and_compile",
                );
                let _ = compiled_opt.map(|compiled| {
                    if filter == PlanFilter::All {
                        let expected_ctx = compute_exact_dag_exit_context(&filtered);
                        let (clean_ctx, t1) = execute_compiled_plan_exact(
                            &compiled,
                            seed.wrapping_add(u64::try_from(kind).unwrap_or(0)),
                            Capacity::const_new::<4>(),
                            FaultProfile::clean(),
                            &mut failure,
                        );
                        let chaos_profile = FaultProfile {
                            reorder_pct: Percent::HUNDRED,
                            store_fault_pct: Percent::const_new::<25>(),
                            ..FaultProfile::clean()
                        };
                        let (chaos_ctx, t2) = execute_compiled_plan_exact(
                            &compiled,
                            seed.wrapping_add(100 + u64::try_from(kind).unwrap_or(0)),
                            Capacity::const_new::<1>(),
                            chaos_profile,
                            &mut failure,
                        );
                        record_check(
                            &mut failure,
                            all_true(&[clean_ctx == expected_ctx, chaos_ctx == expected_ctx]),
                            "plan_dag_exact_exit_context",
                        );
                        exact_context_runs_verified += 2;
                        confluence_trials_passed += t1 + t2;
                    }
                });
            }
            topologies_verified += 1;
        });
    }

    finish_oracle(failure).map(|()| PlanDagOracleReport {
        seed: SimSeed(seed),
        topologies_verified,
        exact_context_runs_verified,
        confluence_trials_passed,
    })
}

fn sample_model_route(rng: &mut SimRng, idx: usize) -> Option<ModelRoute> {
    let providers = ProviderFamily::members();
    let provider = providers[rng.next_usize_below(providers.len())];
    let budgets = [1u32, 64, 4096, 32_768];
    let raw_budget = budgets[rng.next_usize_below(budgets.len())];
    ModelName::try_new(format!("model-{idx}"))
        .ok()
        .zip(core::num::NonZeroU32::new(raw_budget).and_then(|nz| TokenBudget::try_new(nz).ok()))
        .map(|(model, budget)| ModelRoute::new(provider, model, budget))
}

fn verify_atlas_combinators_and_catalog(
    rng: &mut SimRng,
    failure: &mut Option<&'static str>,
) -> (usize, usize) {
    let mut rejections = 0usize;
    rejections += usize::from(sequence::<u32>(vec![]) == Err(CombinatorError::EmptySteps));
    rejections +=
        usize::from(fan_out_join::<u32>(1, vec![], 2) == Err(CombinatorError::EmptyBranches));
    rejections += usize::from(
        guarded_branch::<u32>(
            1,
            vec![(GuardTag::const_new::<1>(), 2), (GuardTag::const_new::<1>(), 3)],
            None,
        )
        .is_err(),
    );

    let comp_ok = with_terminal_branch::<u32>(1, 2)
        .ok()
        .and_then(|b| composite_step(b).ok())
        .is_some_and(|c| c.net().transitions().len() == 1);
    record_check(failure, comp_ok, "atlas_comp_single");

    let mut catalog: InMemoryPatternCatalog<u32, GuardTag> = InMemoryPatternCatalog::new();
    let mut model: BTreeMap<(PatternId, PatternVersion), WorkflowNet<u32, GuardTag>> =
        BTreeMap::new();
    let mut checks = 0usize;
    for p_idx in 0..3usize {
        let _ = PatternId::try_new(format!("pat/track-{p_idx}")).map(|pid| {
            for ver_num in 1u16..=3u16 {
                let step_cap = 100 + u32::try_from(rng.next_usize_below(50)).unwrap_or(0);
                let _ = PatternVersion::try_from_u16(ver_num)
                    .zip(sequence(vec![step_cap]).ok())
                    .map(|(ver, wf)| {
                        let reg1 =
                            catalog.register(Pattern::new(pid.clone(), ver, wf.clone())).is_ok();
                        drop(model.insert((pid.clone(), ver), wf.clone()));
                        let reg_dup = catalog.register(Pattern::new(pid.clone(), ver, wf)).is_err();
                        record_check(failure, all_true(&[reg1, reg_dup]), "atlas_pat_reg_dup");
                        checks += 1;
                    });
            }
            record_check(
                failure,
                catalog.latest(&pid).map(Pattern::version)
                    == Some(PatternVersion::const_new::<3>()),
                "atlas_latest_ver",
            );
            for ver_num in 1u16..=3u16 {
                let exact_ok = PatternVersion::try_from_u16(ver_num).is_some_and(|ver| {
                    catalog.get(&pid, ver).map(Pattern::workflow) == model.get(&(pid.clone(), ver))
                });
                record_check(failure, exact_ok, "atlas_pat_exact_match");
                checks += 1;
            }
        });
    }
    (rejections, checks)
}

fn verify_builtin_sdlc_catalog(
    policy: &RoutingPolicy,
    failure: &mut Option<&'static str>,
) -> usize {
    let mut sdlc_catalog = InMemoryPatternCatalog::new();
    record_check(
        failure,
        register_builtin_sdlc_patterns(&mut sdlc_catalog).is_ok(),
        "atlas_sdlc_register",
    );
    let builtins = builtin_sdlc_patterns();
    for pat in &builtins {
        let resolved = sdlc_catalog.get(pat.id(), pat.version());
        let summary_ok = policy
            .summarize_workflow(pat.workflow())
            .is_ok_and(|summary| *summary.total_transitions() > 0);
        record_check(failure, all_true(&[resolved == Some(pat), summary_ok]), "atlas_sdlc_match");
    }
    builtins.len()
}

fn verify_cost_summary_identities(
    policy: &RoutingPolicy,
    actions: &[WorkflowAction],
    expected_native: u16,
    expected_llm: u16,
    expected_budget: u64,
    failure: &mut Option<&'static str>,
) {
    let from_wf = sequence::<WorkflowAction>(actions.to_vec())
        .ok()
        .and_then(|wf| policy.summarize_workflow(&wf).ok());
    let from_slice = WorkflowCostSummary::summarize_actions(policy, actions);
    let folded =
        actions.iter().try_fold(WorkflowCostSummary::zero(), |acc, a| acc.record_action(policy, a));
    let split = actions.len() / 2;
    let left = WorkflowCostSummary::summarize_actions(policy, &actions[..split]);
    let right = WorkflowCostSummary::summarize_actions(policy, &actions[split..]);
    let merged_lr = left.zip(right).and_then(|(l, r)| l.merge(r));
    let merged_rl = right.zip(left).and_then(|(r, l)| r.merge(l));

    let ok = from_wf.is_some_and(|summary| {
        all_true(&[
            from_slice == Some(summary),
            folded == Some(summary),
            merged_lr == Some(summary),
            merged_rl == Some(summary),
            *summary.native_transitions() == expected_native,
            *summary.llm_transitions() == expected_llm,
            *summary.total_transitions() == expected_native + expected_llm,
            *summary.max_llm_token_budget() == expected_budget,
            (*summary.max_llm_token_budget() == 0) == (*summary.llm_transitions() == 0),
        ])
    });
    record_check(failure, ok, "atlas_cost_summary_identities");
}

fn verify_atlas_routing_and_sdlc(
    rng: &mut SimRng,
    failure: &mut Option<&'static str>,
) -> Option<(usize, usize)> {
    let routes: Vec<ModelRoute> = (0..5).filter_map(|i| sample_model_route(rng, i)).collect();
    routes.try_into().ok().map(|[r0, r1, r2, r3, r4]: [ModelRoute; 5]| {
        let policy = RoutingPolicy::new(r0.clone(), r1.clone(), r2.clone(), r3.clone(), r4.clone());
        record_check(
            failure,
            all_true(&[
                policy.route_for(CapabilityClass::Plan) == &r0,
                policy.route_for(CapabilityClass::Implement) == &r1,
                policy.route_for(CapabilityClass::Review) == &r2,
                policy.route_for(CapabilityClass::Fixup) == &r3,
                policy.route_for(CapabilityClass::Summarize) == &r4,
            ]),
            "atlas_route_for",
        );

        let ops = NativeOperation::members();
        let caps = CapabilityClass::members();
        let mut actions = Vec::new();
        let mut expected_native = 0u16;
        let mut expected_llm = 0u16;
        let mut expected_budget = 0u64;
        let action_count = 3 + rng.next_usize_below(4);
        for idx in 0..action_count {
            let _ = StepLabel::try_new(format!("step-{idx}")).map(|label| {
                let action = if rng.chance_percent(50) {
                    let op = ops[rng.next_usize_below(ops.len())];
                    expected_native += 1;
                    let act = WorkflowAction::native(label, op);
                    let plan = policy.resolve_action(&act);
                    record_check(
                        failure,
                        all_true(&[
                            plan == ActionExecutionPlan::Native { operation: op },
                            plan.token_cost_bound() == 0,
                        ]),
                        "atlas_resolve_native",
                    );
                    act
                } else {
                    let cap = caps[rng.next_usize_below(caps.len())];
                    expected_llm += 1;
                    let expected_route = policy.route_for(cap);
                    let cost = expected_route.token_budget().as_inner().get();
                    expected_budget += u64::from(cost);
                    let act = WorkflowAction::llm(label, cap);
                    let plan = policy.resolve_action(&act);
                    record_check(
                        failure,
                        all_true(&[
                            plan == ActionExecutionPlan::Llm {
                                capability: cap,
                                route: expected_route.clone(),
                            },
                            plan.token_cost_bound() == cost,
                        ]),
                        "atlas_resolve_llm",
                    );
                    act
                };
                actions.push(action);
            });
        }

        verify_cost_summary_identities(
            &policy,
            &actions,
            expected_native,
            expected_llm,
            expected_budget,
            failure,
        );
        let sdlc_count = verify_builtin_sdlc_catalog(&policy, failure);
        (actions.len(), sdlc_count)
    })
}

/// Run the Atlas combinator, multi-version catalog, `RoutingPolicy`,
/// `WorkflowCostSummary`, and built-in SDLC pattern conformance track.
///
/// # Errors
///
/// Returns [`SimError`] if any combinator, catalog, routing, cost-summary, or
/// SDLC pattern invariant diverges.
pub fn run_atlas_combinator_and_routing_track(seed: u64) -> Result<AtlasRoutingReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x510e_527f_9b05_688c);
    let mut failure = None;
    let (combinator_rejections, catalog_checks_verified) =
        verify_atlas_combinators_and_catalog(&mut rng, &mut failure);
    let (actions_verified, sdlc_patterns_verified) =
        verify_atlas_routing_and_sdlc(&mut rng, &mut failure).unwrap_or((0, 0));

    finish_oracle(failure).map(|()| AtlasRoutingReport {
        seed: SimSeed(seed),
        combinator_rejections,
        catalog_checks_verified,
        actions_verified,
        sdlc_patterns_verified,
    })
}

#[cfg(test)]
#[path = "../tests/unit/plan_atlas_tracks.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/plan_atlas_tracks.rs"]
mod proptests;
