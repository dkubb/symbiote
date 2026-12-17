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
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::SessionId;
use symbiote_petri::{GuardTag, WorkflowNet};
use symbiote_plan::{
    PlanFilter, PlanStepKind, PlanTask, PlanYaml, TaskAssignee, TaskBranch, TaskDescription,
    TaskGraph, TaskId, TaskStatus, TaskTitle, TaskWorktreePath, parse_plan_yaml,
};
use symbiote_runtime::{Coordinator, DeterministicEnv, TickKind, TickOutcome};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::{
    OracleError, check_no_stranded_jobs, check_worker_ownership_on_completion,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, all_true, ensure_oracle, load_snapshot_for_sim,
    start_session_with_retries, step_sim_worker_or_halt, step_tick_with_store_parity,
};
use crate::worker::{CapabilityBehavior, SimWorker};

const fn state_err(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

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
            '\r' => out.push_str("\\r"),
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
            let safe_plain = !raw.is_empty()
                && !raw.starts_with([
                    '\'', '"', '|', '>', '[', ']', '{', '}', ',', '&', '*', '!', '?', '-', ':',
                    '#', '%', '@', '`',
                ])
                && !raw.contains(": ")
                && !raw.contains(" #")
                && !raw.ends_with(':')
                && !matches!(raw, "~" | "null" | "Null" | "NULL");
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
    let mut tasks = Vec::with_capacity(count);
    for idx in 0..count {
        let id = TaskId::from_str(&format!("G-{idx:02}")).ok()?;
        let raw_title = tricky_titles[rng.next_usize_below(tricky_titles.len())];
        let title = TaskTitle::from_str(&format!("{raw_title} {idx}")).ok()?;
        let status = statuses[rng.next_usize_below(statuses.len())];
        let mut deps = Vec::new();
        for prev in 0..idx {
            if rng.chance_percent(45) {
                deps.push(TaskId::from_str(&format!("G-{prev:02}")).ok()?);
            }
        }
        let mut task = PlanTask::new(id, title, status).with_depends_on(deps);
        if rng.chance_percent(60) {
            let desc = if rng.chance_percent(50) {
                format!("line one {idx}\nline two: # note — café → ok")
            } else {
                format!("single line desc {idx}: unicode café")
            };
            task = task.with_description(TaskDescription::from_str(&desc).ok()?);
        }
        if rng.chance_percent(40) {
            task = task.with_git_branch(TaskBranch::from_str(&format!("dkubb/add/g-{idx}")).ok()?);
        }
        if rng.chance_percent(40) {
            task = task
                .with_git_worktree_path(TaskWorktreePath::from_str(&format!("wt/g-{idx}")).ok()?);
        }
        if rng.chance_percent(40) {
            task = task.with_assignee(TaskAssignee::from_str(&format!("agent-{idx}")).ok()?);
        }
        tasks.push(task);
    }
    TaskGraph::try_new(tasks).ok()
}

/// Run the grammar-aware YAML round-tripper and hostile YAML classifier track.
///
/// # Errors
///
/// Returns [`SimError`] if any valid grammar YAML fails exact round-trip or any
/// hostile YAML document fails to reject deterministically.
pub fn run_plan_grammar_and_hostile_yaml_track(seed: u64) -> Result<PlanGrammarReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x6a09_e667_bb67_ae85);
    let mut valid_round_trips = 0usize;
    for _ in 0..4 {
        let graph =
            build_adversarial_valid_graph(&mut rng).ok_or(state_err("plan_grammar_build"))?;
        let yaml = render_grammar_yaml(&graph, &mut rng);
        let parsed = parse_plan_yaml(
            &PlanYaml::try_new(yaml.clone()).ok().ok_or(state_err("plan_grammar_yaml_bounds"))?,
        )
        .ok()
        .ok_or(state_err("plan_grammar_parse"))?;
        ensure_oracle(parsed == graph, "plan_grammar_round_trip")?;
        let reparsed = TaskGraph::from_str(&yaml).ok().ok_or(state_err("plan_grammar_from_str"))?;
        ensure_oracle(reparsed == graph, "plan_grammar_determinism")?;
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
        let first = TaskGraph::from_str(raw);
        let second = TaskGraph::from_str(raw);
        let ok = match (first, second) {
            (Err(e1), Err(e2)) => e1 == e2 && !e1.to_string().is_empty(),
            _ => false,
        };
        ensure_oracle(ok, "plan_hostile_reject_deterministic")?;
        hostile_rejections += 1;
    }

    let empty_graph =
        TaskGraph::from_str("tasks: []\n").ok().ok_or(state_err("plan_empty_graph_parse"))?;
    ensure_oracle(
        empty_graph.is_empty() && empty_graph.compile(PlanFilter::All).is_err(),
        "plan_empty_graph_compile_refused",
    )?;

    Ok(PlanGrammarReport { seed: SimSeed(seed), valid_round_trips, hostile_rejections })
}

fn build_topology_tasks(kind: usize, rng: &mut SimRng) -> Option<Vec<PlanTask>> {
    let mk = |idx: usize, status: TaskStatus, deps: Vec<usize>| -> Option<PlanTask> {
        let id = TaskId::from_str(&format!("D-{idx:02}")).ok()?;
        let title = TaskTitle::from_str(&format!("Dag task {idx}")).ok()?;
        let dep_ids: Vec<TaskId> = deps
            .into_iter()
            .map(|d| TaskId::from_str(&format!("D-{d:02}")).ok())
            .collect::<Option<_>>()?;
        Some(PlanTask::new(id, title, status).with_depends_on(dep_ids))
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
    let Some(first) = branches.first() else {
        return Vec::new();
    };
    let mut prefix = first.len();
    for branch in &branches[1..] {
        let lcp = first.iter().zip(branch.iter()).take_while(|(a, b)| a == b).count();
        prefix = prefix.min(lcp);
    }
    let mut out = first[..prefix].to_vec();
    for branch in branches {
        out.extend_from_slice(&branch[prefix..]);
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
) -> Result<(Vec<String>, usize), SimError> {
    let mut worker = SimWorker::new(SimSeed(seed), profile);
    for (&cap_id, binding) in compiled.bindings() {
        let delta = match binding.kind() {
            PlanStepKind::PlanFork => "plan-fork".to_owned(),
            PlanStepKind::PlanJoin => "plan-join".to_owned(),
            PlanStepKind::Task => binding.task().map_or_else(
                || "task:unknown".to_owned(),
                |t| format!("task:{}", t.task_id().as_str()),
            ),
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
    start_session_with_retries(
        &mut coord,
        SessionId::const_new::<1>(),
        compiled.workflow().clone(),
        Context::singleton("plan-init".to_owned()),
        GuardTag::const_new::<1>(),
        capacity,
        &mut store_faults,
    )?;

    let mut ticks = 0usize;
    while ticks < 1024 {
        let Some(outcome) =
            step_tick_with_store_parity(&mut coord, capacity, &mut ticks, &mut store_faults)?
        else {
            continue;
        };
        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                check_no_stranded_jobs(coord.view()).map_err(SimError::Oracle)?;
                check_worker_ownership_on_completion(coord.worker(), coord.view())
                    .map_err(SimError::Oracle)?;
                let snap = load_snapshot_for_sim(coord.store())?;
                let conf = verify_replay_confluence_with_contexts(
                    &snap,
                    coord.contexts(),
                    seed ^ 0x9988_7766,
                    4,
                )
                .map_err(SimError::Oracle)?;
                let items = exit_tokens
                    .first()
                    .and_then(|t| coord.contexts().get(*t.data()))
                    .map_or_default(|c| c.items().to_vec());
                return Ok((items, conf.trials_passed));
            }
            TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. } => {}
            TickOutcome::Blocked(_) | TickOutcome::Idle => {
                step_sim_worker_or_halt(coord.worker_mut(), outcome.kind())?;
            }
            TickOutcome::Stuck(_) => return Err(SimError::SessionDidNotComplete(TickKind::Stuck)),
        }
    }
    Err(SimError::TickBudgetExceeded { limit: 1024 })
}

/// Run the structured plan-DAG topology and exact independent `Context` oracle track.
///
/// # Errors
///
/// Returns [`SimError`] if permutation invariance, filter model, budget parity,
/// exact exit `Context` oracle, or replay confluence fail.
pub fn run_plan_dag_context_oracle_track(seed: u64) -> Result<PlanDagOracleReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x3c6e_f372_fe94_f82b);
    let mut topologies_verified = 0usize;
    let mut exact_context_runs_verified = 0usize;
    let mut confluence_trials_passed = 0usize;

    for kind in 0..4usize {
        let tasks = build_topology_tasks(kind, &mut rng).ok_or(state_err("plan_dag_build"))?;
        let graph = TaskGraph::try_new(tasks.clone()).ok().ok_or(state_err("plan_dag_new"))?;
        let mut shuffled = tasks;
        rng.shuffle(&mut shuffled);
        let perm_graph = TaskGraph::try_new(shuffled).ok().ok_or(state_err("plan_dag_perm"))?;
        ensure_oracle(graph == perm_graph, "plan_dag_permutation_invariance")?;

        for filter in [PlanFilter::All, PlanFilter::PendingOnly, PlanFilter::Runnable] {
            let filtered = graph.filter(filter);
            let actual_ids: BTreeSet<TaskId> =
                filtered.tasks().iter().map(|t| t.id().clone()).collect();
            ensure_oracle(actual_ids == ref_filter_ids(&graph, filter), "plan_dag_filter_model")?;
            if !filtered.tasks().is_empty() {
                let budget = filtered.compiled_budget();
                let compiled = graph.compile(filter).ok().ok_or(state_err("plan_dag_compile"))?;
                ensure_oracle(budget.is_some(), "plan_dag_budget_parity")?;
                if filter == PlanFilter::All {
                    let expected_ctx = compute_exact_dag_exit_context(&filtered);
                    let (clean_ctx, t1) = execute_compiled_plan_exact(
                        &compiled,
                        seed.wrapping_add(u64::try_from(kind).unwrap_or(0)),
                        Capacity::const_new::<4>(),
                        FaultProfile::clean(),
                    )?;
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
                    )?;
                    ensure_oracle(
                        clean_ctx == expected_ctx && chaos_ctx == expected_ctx,
                        "plan_dag_exact_exit_context",
                    )?;
                    exact_context_runs_verified += 2;
                    confluence_trials_passed += t1 + t2;
                }
            }
        }
        topologies_verified += 1;
    }

    Ok(PlanDagOracleReport {
        seed: SimSeed(seed),
        topologies_verified,
        exact_context_runs_verified,
        confluence_trials_passed,
    })
}

fn sample_model_route(rng: &mut SimRng, idx: usize) -> Result<ModelRoute, SimError> {
    let providers = ProviderFamily::members();
    let provider = providers[rng.next_usize_below(providers.len())];
    let model =
        ModelName::try_new(format!("model-{idx}")).ok().ok_or(state_err("atlas_route_model"))?;
    let budgets = [1u32, 64, 4096, 32_768];
    let raw_budget = budgets[rng.next_usize_below(budgets.len())];
    let budget = TokenBudget::try_new(
        core::num::NonZeroU32::new(raw_budget).ok_or(state_err("atlas_route_budget_nz"))?,
    )
    .ok()
    .ok_or(state_err("atlas_route_budget"))?;
    Ok(ModelRoute::new(provider, model, budget))
}

fn verify_atlas_combinators_and_catalog(rng: &mut SimRng) -> Result<(usize, usize), SimError> {
    let mut rejections = 0usize;
    rejections += usize::from(matches!(sequence::<u32>(vec![]), Err(CombinatorError::EmptySteps)));
    rejections += usize::from(matches!(
        fan_out_join::<u32>(1, vec![], 2),
        Err(CombinatorError::EmptyBranches)
    ));
    rejections += usize::from(
        guarded_branch::<u32>(
            1,
            vec![(GuardTag::const_new::<1>(), 2), (GuardTag::const_new::<1>(), 3)],
            None,
        )
        .is_err(),
    );

    // Exercise with_terminal_branch and composite_step on valid combinator outputs.
    let branched = with_terminal_branch::<u32>(1, 2).ok().ok_or(state_err("atlas_term"))?;
    let comp = composite_step(branched).ok().ok_or(state_err("atlas_comp"))?;
    ensure_oracle(comp.net().transitions().len() == 1, "atlas_comp_single")?;

    // Differential multi-version PatternCatalog vs BTreeMap reference.
    let mut catalog: InMemoryPatternCatalog<u32, GuardTag> = InMemoryPatternCatalog::new();
    let mut model: BTreeMap<(PatternId, PatternVersion), WorkflowNet<u32, GuardTag>> =
        BTreeMap::new();
    let mut checks = 0usize;
    for p_idx in 0..3usize {
        let pid =
            PatternId::try_new(format!("pat/track-{p_idx}")).ok().ok_or(state_err("atlas_pid"))?;
        for ver_num in 1u16..=3u16 {
            let ver = PatternVersion::try_new(ver_num).ok().ok_or(state_err("atlas_ver"))?;
            let step_cap = 100 + u32::try_from(rng.next_usize_below(50)).unwrap_or(0);
            let wf = sequence(vec![step_cap]).ok().ok_or(state_err("atlas_pat_wf"))?;
            catalog
                .register(Pattern::new(pid.clone(), ver, wf.clone()))
                .ok()
                .ok_or(state_err("atlas_pat_reg"))?;
            drop(model.insert((pid.clone(), ver), wf.clone()));
            ensure_oracle(
                catalog.register(Pattern::new(pid.clone(), ver, wf)).is_err(),
                "atlas_pat_dup",
            )?;
            checks += 1;
        }
        let latest = catalog.latest(&pid).ok_or(state_err("atlas_pat_latest"))?;
        ensure_oracle(latest.version() == PatternVersion::const_new::<3>(), "atlas_latest_ver")?;
        for ver_num in 1u16..=3u16 {
            let ver = PatternVersion::try_new(ver_num).ok().ok_or(state_err("atlas_ver2"))?;
            let found = catalog.get(&pid, ver).ok_or(state_err("atlas_pat_exact"))?;
            ensure_oracle(
                model.get(&(pid.clone(), ver)) == Some(found.workflow()),
                "atlas_pat_exact_match",
            )?;
            checks += 1;
        }
    }
    Ok((rejections, checks))
}

/// Run the Atlas combinator, multi-version catalog, `RoutingPolicy`,
/// `WorkflowCostSummary`, and built-in SDLC pattern conformance track.
///
fn verify_builtin_sdlc_catalog(policy: &RoutingPolicy) -> Result<usize, SimError> {
    let mut sdlc_catalog = InMemoryPatternCatalog::new();
    register_builtin_sdlc_patterns(&mut sdlc_catalog)
        .ok()
        .ok_or(state_err("atlas_sdlc_register"))?;
    let builtins = builtin_sdlc_patterns();
    for pat in &builtins {
        let resolved =
            sdlc_catalog.get(pat.id(), pat.version()).ok_or(state_err("atlas_sdlc_resolve"))?;
        ensure_oracle(resolved == pat, "atlas_sdlc_match")?;
        let summary = policy
            .summarize_workflow(pat.workflow())
            .ok()
            .ok_or(state_err("atlas_sdlc_summary"))?;
        ensure_oracle(*summary.total_transitions() > 0, "atlas_sdlc_nonempty")?;
    }
    Ok(builtins.len())
}

fn verify_atlas_routing_and_sdlc(rng: &mut SimRng) -> Result<(usize, usize), SimError> {
    let r_plan = sample_model_route(rng, 0)?;
    let r_impl = sample_model_route(rng, 1)?;
    let r_review = sample_model_route(rng, 2)?;
    let r_fixup = sample_model_route(rng, 3)?;
    let r_sum = sample_model_route(rng, 4)?;
    let policy = RoutingPolicy::new(
        r_plan.clone(),
        r_impl.clone(),
        r_review.clone(),
        r_fixup.clone(),
        r_sum.clone(),
    );
    ensure_oracle(
        all_true(&[
            policy.route_for(CapabilityClass::Plan) == &r_plan,
            policy.route_for(CapabilityClass::Implement) == &r_impl,
            policy.route_for(CapabilityClass::Review) == &r_review,
            policy.route_for(CapabilityClass::Fixup) == &r_fixup,
            policy.route_for(CapabilityClass::Summarize) == &r_sum,
        ]),
        "atlas_route_for",
    )?;

    let ops = NativeOperation::members();
    let caps = CapabilityClass::members();
    let mut actions = Vec::new();
    let mut expected_native = 0u16;
    let mut expected_llm = 0u16;
    let mut expected_budget = 0u64;
    let action_count = 3 + rng.next_usize_below(4);
    for idx in 0..action_count {
        let label =
            StepLabel::try_new(format!("step-{idx}")).ok().ok_or(state_err("atlas_step_label"))?;
        let action = if rng.chance_percent(50) {
            let op = ops[rng.next_usize_below(ops.len())];
            expected_native += 1;
            let act = WorkflowAction::native(label, op);
            ensure_oracle(
                matches!(
                    policy.resolve_action(&act),
                    ActionExecutionPlan::Native { operation } if operation == op
                ) && policy.resolve_action(&act).token_cost_bound() == 0,
                "atlas_resolve_native",
            )?;
            act
        } else {
            let cap = caps[rng.next_usize_below(caps.len())];
            expected_llm += 1;
            let expected_route = policy.route_for(cap);
            let cost = expected_route.token_budget().as_inner().get();
            expected_budget += u64::from(cost);
            let act = WorkflowAction::llm(label, cap);
            let plan = policy.resolve_action(&act);
            ensure_oracle(
                matches!(
                    &plan,
                    ActionExecutionPlan::Llm { capability, route }
                        if *capability == cap && route == expected_route
                ) && plan.token_cost_bound() == cost,
                "atlas_resolve_llm",
            )?;
            act
        };
        actions.push(action);
    }

    let wf =
        sequence::<WorkflowAction>(actions.clone()).ok().ok_or(state_err("atlas_action_wf"))?;
    let from_wf = policy.summarize_workflow(&wf).ok().ok_or(state_err("atlas_sum_wf"))?;
    let from_slice = WorkflowCostSummary::summarize_actions(&policy, &actions)
        .ok_or(state_err("atlas_sum_slice"))?;
    let mut folded = WorkflowCostSummary::zero();
    for action in &actions {
        folded = folded.record_action(&policy, action).ok_or(state_err("atlas_fold"))?;
    }
    let split = actions.len() / 2;
    let left = WorkflowCostSummary::summarize_actions(&policy, &actions[..split])
        .ok_or(state_err("atlas_left"))?;
    let right = WorkflowCostSummary::summarize_actions(&policy, &actions[split..])
        .ok_or(state_err("atlas_right"))?;
    let merged_lr = left.merge(right).ok_or(state_err("atlas_merge_lr"))?;
    let merged_rl = right.merge(left).ok_or(state_err("atlas_merge_rl"))?;

    ensure_oracle(
        all_true(&[
            from_wf == from_slice,
            from_wf == folded,
            from_wf == merged_lr,
            merged_lr == merged_rl,
            *from_wf.native_transitions() == expected_native,
            *from_wf.llm_transitions() == expected_llm,
            *from_wf.total_transitions() == expected_native + expected_llm,
            *from_wf.max_llm_token_budget() == expected_budget,
            (*from_wf.max_llm_token_budget() == 0) == (*from_wf.llm_transitions() == 0),
        ]),
        "atlas_cost_summary_identities",
    )?;

    let sdlc_count = verify_builtin_sdlc_catalog(&policy)?;
    Ok((actions.len(), sdlc_count))
}

/// # Errors
///
/// Returns [`SimError`] if any combinator, catalog, routing, cost-summary, or
/// SDLC pattern invariant diverges.
pub fn run_atlas_combinator_and_routing_track(seed: u64) -> Result<AtlasRoutingReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x510e_527f_9b05_688c);
    let (combinator_rejections, catalog_checks_verified) =
        verify_atlas_combinators_and_catalog(&mut rng)?;
    let (actions_verified, sdlc_patterns_verified) = verify_atlas_routing_and_sdlc(&mut rng)?;

    Ok(AtlasRoutingReport {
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
