//! Plan-to-Petri deterministic simulation chaos scenario: randomized acyclic
//! `TaskGraph` generation, YAML serialization/parsing round-trips, hostile YAML
//! fuzzing, `WorkflowNet` compilation, bimodal runtime chaos, differential
//! capacity verification, and context-verified replay confluence.

use core::fmt::Write as _;
use core::str::FromStr;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_kernel::{CapabilityId, Fact, JobId, SessionId};
use symbiote_petri::{GuardTag, PlaceId, PortKind, TransitionId, WorkflowNet};
use symbiote_plan::{
    CompileError, CompiledPlan, PlanFilter, PlanStepKind, PlanTask, PlanYaml, TaskAssignee,
    TaskBranch, TaskDescription, TaskGraph, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
    classify_dependency_ports, parse_plan_yaml,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogSnapshot, EventLogStore, RuntimeError, TickKind,
    TickOutcome,
};
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, Ranker, SchedulerPolicy,
};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::{
    OracleError, check_step_invariants_with_contexts, check_store_parity,
    verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
};
use crate::worker::{CapabilityBehavior, SimWorker};

const MAX_PLAN_TICKS: usize = 4096;
const MAX_PLAN_CRASHES: usize = 10;

/// Verification summary returned by [`run_plan_to_petri_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanChaosReport {
    /// Seed driving `TaskGraph` synthesis, YAML formatting, and fault injection.
    pub seed: SimSeed,
    /// [`PlanFilter`] compiled and executed through `Coordinator`.
    pub filter: PlanFilter,
    /// Total tasks in the generated root `TaskGraph`.
    pub total_tasks: usize,
    /// Number of filtered tasks compiled into the active `WorkflowNet`.
    pub compiled_tasks: usize,
    /// Whether the compiled `WorkflowNet` inserted synthetic `PlanFork`.
    pub has_plan_fork: bool,
    /// Whether the compiled `WorkflowNet` inserted synthetic `PlanJoin`.
    pub has_plan_join: bool,
    /// Count of transitively redundant dependency edges identified by `classify_dependency_ports`.
    pub transitive_edges: usize,
    /// Total `Coordinator::tick` calls executed during the bimodal chaos run.
    pub ticks: usize,
    /// Mid-flight `Coordinator::recover` crashes survived.
    pub crashes_recovered: usize,
    /// Transient `EventLogStore` persistence faults recovered.
    pub store_faults_recovered: usize,
    /// Protocol-hostile or stale worker reports cleanly refused via `ReportRefused`.
    pub reports_refused: usize,
    /// Total context-verified causal linearizations checked via `verify_replay_confluence_with_contexts`.
    pub confluence_trials_passed: usize,
    /// Count of hostile YAML documents rejected fail-closed by `parse_plan_yaml` / `TaskGraph::from_str`.
    pub yaml_faults_rejected: usize,
    /// Count of invalid DAG structures rejected fail-closed by `TaskGraph::try_new` / `compile`.
    pub graph_faults_rejected: usize,
    /// Whether differential `Capacity(1)` vs `Capacity(4)` produced identical root exit `Context`.
    pub differential_capacity_verified: bool,
    /// Final `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
}

/// Generate a seeded random acyclic [`TaskGraph`] (covering chains, diamonds,
/// wide multi-root forks, multi-leaf joins, mixed statuses, and optional metadata).
#[must_use]
pub fn generate_random_task_graph(seed: u64) -> Option<TaskGraph> {
    let mut rng = SimRng::from_u64(seed ^ 0x9e37_79b9_7f4a_7c15);
    let task_count = 1 + rng.next_usize_below(10);
    let status_pool = [
        TaskStatus::Pending,
        TaskStatus::Pending,
        TaskStatus::Active,
        TaskStatus::Completed,
        TaskStatus::Error,
    ];
    let density_pct = match rng.next_usize_below(4) {
        0 => 0u8,  // Wide disconnected multi-root + multi-leaf (forces PlanFork + PlanJoin)
        1 => 25u8, // Sparse DAG / diamond
        2 => 40u8, // Medium DAG
        _ => 55u8, // Layered DAG
    };

    let mut tasks = Vec::with_capacity(task_count);
    for i in 0..task_count {
        let mut deps = Vec::new();
        for j in 0..i {
            if deps.len() < 3 && rng.chance_percent(density_pct) {
                deps.push(TaskId::from_str(&format!("T-{j:02}")).ok()?);
            }
        }
        let id = TaskId::from_str(&format!("T-{i:02}")).ok()?;
        let title = TaskTitle::from_str(&format!("Plan task {i}")).ok()?;
        // Guarantee at least one Pending root so PendingOnly and Runnable filters frequently hit.
        let status = if i == 0 && rng.chance_percent(70) {
            TaskStatus::Pending
        } else {
            status_pool[rng.next_usize_below(status_pool.len())]
        };
        let mut task = PlanTask::new(id, title, status).with_depends_on(deps);
        if rng.chance_percent(50)
            && let Ok(desc) = TaskDescription::from_str(&format!("Execute step {i}\nverify output"))
        {
            task = task.with_description(desc);
        }
        if rng.chance_percent(45)
            && let Ok(branch) = TaskBranch::from_str(&format!("dkubb/add/plan-t-{i:02}"))
        {
            task = task.with_git_branch(branch);
        }
        if rng.chance_percent(40)
            && let Ok(wt) = TaskWorktreePath::from_str(&format!("worktrees/plan-{i:02}"))
        {
            task = task.with_git_worktree_path(wt);
        }
        if rng.chance_percent(40)
            && let Ok(assignee) = TaskAssignee::from_str(&format!("worker-{i}"))
        {
            task = task.with_assignee(assignee);
        }
        tasks.push(task);
    }

    if rng.chance_percent(50) {
        rng.shuffle(&mut tasks);
    }
    TaskGraph::try_new(tasks).ok()
}

/// Render `task_graph` into valid `dag-chart` YAML exercising plain, single-quoted,
/// double-quoted, block (`|` / `>` with strip/clip/keep chomping and explicit
/// indentation) scalars, document markers, inline and block `depends_on` lists,
/// and auxiliary `dag-chart` audit metadata (`error`, `evidence`, `git_base_revision`,
/// `git_head_revision`, `git_prerequisites`).
#[must_use]
pub fn render_task_graph_yaml(task_graph: &TaskGraph, seed: u64) -> String {
    let mut rng = SimRng::from_u64(seed ^ 0xbf58_476d_1ce4_e5b9);
    let mut out = String::new();
    if rng.chance_percent(50) {
        let _ = writeln!(out, "---");
    }
    let _ = writeln!(out, "# generated dag-chart plan");
    let _ = writeln!(out, "tasks:");
    for (idx, task) in task_graph.tasks().iter().enumerate() {
        let _ = writeln!(out, "  - id: {}", format_yaml_scalar(task.id().as_str()));
        render_task_title(&mut out, task.title().as_str(), idx, &mut rng);
        let _ = writeln!(out, "    status: {} # status comment", task.status().as_str());
        if let Some(desc) = task.description() {
            render_task_description(&mut out, desc.as_str(), idx, &mut rng);
        }
        render_depends_on(&mut out, task.depends_on(), &mut rng);
        if let Some(branch) = task.git_branch() {
            let _ = writeln!(out, "    git_branch: {}", format_yaml_scalar(branch.as_str()));
        }
        if let Some(wt) = task.git_worktree_path() {
            let _ = writeln!(out, "    git_worktree_path: {}", format_yaml_scalar(wt.as_str()));
        }
        if let Some(assignee) = task.assignee() {
            let rendered = format_yaml_scalar(assignee.as_str());
            if rng.chance_percent(35) {
                let _ = writeln!(out, "    assignee:");
                let _ = writeln!(out, "      {rendered}");
            } else {
                let _ = writeln!(out, "    assignee: {rendered}");
            }
        }
        render_audit_metadata(&mut out, task.depends_on(), task.status(), &mut rng);
    }
    if rng.chance_percent(50) {
        let _ = writeln!(out, "...");
    }
    out
}

fn is_yaml_null_token(raw: &str) -> bool {
    matches!(raw, "" | "~" | "null" | "Null" | "NULL")
}

fn contains_unicode_line_separator(raw: &str) -> bool {
    raw.chars().any(|ch| matches!(ch, '\u{0085}' | '\u{2028}' | '\u{2029}'))
}

fn escape_single_quoted(raw: &str) -> String {
    raw.replace('\'', "''")
}

fn escape_double_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0085}' => out.push_str("\\u0085"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
    }
    out
}

fn is_safe_plain_scalar(raw: &str) -> bool {
    !is_yaml_null_token(raw)
        && raw != "..."
        && !raw.starts_with([
            '\'', '"', '|', '>', '[', ']', '{', '}', ',', '&', '*', '!', '?', '-', ':', '#', '%',
            '@', '`',
        ])
        && !raw.contains(": ")
        && !raw.contains(":\t")
        && !raw.contains(" #")
        && !raw.contains("\t#")
        && !raw.ends_with(':')
        && !raw.contains(['\n', '\r'])
        && !contains_unicode_line_separator(raw)
}

fn format_yaml_scalar(raw: &str) -> String {
    if is_safe_plain_scalar(raw) {
        raw.to_owned()
    } else {
        format!("\"{}\"", escape_double_quoted(raw))
    }
}

fn render_task_title(out: &mut String, title: &str, idx: usize, rng: &mut SimRng) {
    let choice = (idx + rng.next_usize_below(4)) % 4;
    if choice == 0 && is_safe_plain_scalar(title) {
        let _ = writeln!(out, "    title: {title}");
    } else if choice == 1 {
        let _ = writeln!(out, "    title: '{}' # single quoted", escape_single_quoted(title));
    } else if choice == 2 {
        let _ = writeln!(out, "    title: \"{}\" # double quoted", escape_double_quoted(title));
    } else {
        let _ = writeln!(out, "    title:");
        let _ = writeln!(out, "      \"{}\"", escape_double_quoted(title));
    }
}

fn render_task_description(out: &mut String, desc: &str, idx: usize, rng: &mut SimRng) {
    // Double-quote descriptions containing carriage returns or Unicode line
    // separators (`U+0085`, `U+2028`, `U+2029`) so raw separators are escaped
    // cleanly and round-trip equality (`parsed == original`) holds exactly.
    if desc.contains('\r') || contains_unicode_line_separator(desc) {
        let _ = writeln!(out, "    description: \"{}\"", escape_double_quoted(desc));
        return;
    }
    // Use lossless literal block scalars (`|` / `|-` / `|+` / `|2`) so full
    // `TaskGraph` round-trip equality (`parsed == original`) holds exactly.
    let has_leading_space = desc.lines().next().is_some_and(|l| l.starts_with(' '));
    let header = if has_leading_space {
        "|2"
    } else {
        let headers = ["|", "|-", "|+", "|2"];
        headers[(idx + rng.next_usize_below(headers.len())) % headers.len()]
    };
    let _ = writeln!(out, "    description: {header}");
    for line in desc.lines() {
        let _ = writeln!(out, "      {line}");
    }
    if header.ends_with('+') {
        let _ = writeln!(out);
    }
}

fn verify_folded_block_scalar_fixtures() -> bool {
    let fixtures: [(&str, &str); 4] = [
        (
            "tasks:\n  - id: T-FOLD-1\n    title: Folded clip\n    status: pending\n    description: >\n      alpha\n      beta\n",
            "alpha beta",
        ),
        (
            "tasks:\n  - id: T-FOLD-2\n    title: Folded strip paragraph\n    status: pending\n    description: >-\n      para one\n\n      para two\n",
            "para one\npara two",
        ),
        (
            "tasks:\n  - id: T-FOLD-3\n    title: Folded keep with code\n    status: pending\n    description: >+\n      intro\n        indented line\n      outro\n\n",
            "intro\n  indented line\noutro",
        ),
        (
            "tasks:\n  - id: T-FOLD-4\n    title: Folded explicit indent\n    status: pending\n    description: >2\n      first\n      second\n",
            "first second",
        ),
    ];
    for (yaml, expected_desc) in fixtures {
        let Ok(parsed) = TaskGraph::from_str(yaml) else {
            return false;
        };
        let actual_desc =
            parsed.tasks().first().and_then(|t| t.description()).map(TaskDescription::as_str);
        if actual_desc != Some(expected_desc) {
            return false;
        }
    }
    true
}

fn render_audit_metadata(out: &mut String, deps: &[TaskId], status: TaskStatus, rng: &mut SimRng) {
    if status == TaskStatus::Error && rng.chance_percent(50) {
        let _ = writeln!(out, "    error: \"transient \\\"failure\\\"\\nretryable\"");
    }
    if !rng.chance_percent(40) {
        return;
    }
    let _ = writeln!(out, "    evidence: 'verified''s ok \\n trace'");
    let _ = writeln!(out, "    git_base_revision: 0123456789abcdef0123456789abcdef01234567");
    let _ = writeln!(
        out,
        "    git_head_revision: fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
    );
    if let Some(first_dep) = deps.first()
        && rng.chance_percent(60)
    {
        let _ = writeln!(out, "    git_prerequisites:");
        if rng.chance_percent(50) {
            let _ = writeln!(out, "      - id: {}", format_yaml_scalar(first_dep.as_str()));
            let _ = writeln!(out, "        revision: 0123456789abcdef0123456789abcdef01234567");
            let _ = writeln!(
                out,
                "        first_consumer: fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210"
            );
        } else {
            let _ = writeln!(out, "      -");
            let _ = writeln!(out, "        id: '{}'", escape_single_quoted(first_dep.as_str()));
            let _ = writeln!(out, "        revision: \"0123456789abcdef0123456789abcdef01234567\"");
            let _ =
                writeln!(out, "        first_consumer: 0123456789abcdef0123456789abcdef01234567");
        }
    } else {
        let _ = writeln!(out, "    git_prerequisites: []");
    }
}

fn render_depends_on(out: &mut String, deps: &[TaskId], rng: &mut SimRng) {
    let use_inline = rng.chance_percent(50);
    if deps.is_empty() {
        if use_inline {
            let _ = writeln!(out, "    depends_on: []");
        }
        return;
    }
    if use_inline {
        let joined: Vec<String> = deps
            .iter()
            .enumerate()
            .map(|(i, dep)| match i % 3 {
                0 if is_safe_plain_scalar(dep.as_str()) => dep.as_str().to_owned(),
                1 => format!("'{}'", escape_single_quoted(dep.as_str())),
                _ => format!("\"{}\"", escape_double_quoted(dep.as_str())),
            })
            .collect();
        let _ = writeln!(out, "    depends_on: [{}]", joined.join(", "));
    } else {
        let _ = writeln!(out, "    depends_on:");
        for dep in deps {
            let _ = writeln!(out, "      - {}", format_yaml_scalar(dep.as_str()));
        }
    }
}

const HOSTILE_PLAN_YAMLS: &[&str] = &[
    "",
    "# comment only\n",
    "  indented_top: 1\n",
    "other_key: 1\n",
    "tasks: scalar_not_seq\n",
    "tasks:\n  not_a_dash\n",
    "tasks:\n  - id: T-1\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: invalid_status\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    unknown_field: 42\n",
    "tasks:\n  - id: T-1\n    title: A\n    title: B\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: \"unclosed\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: 'unclosed\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: \"bad\"trailing\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: 'bad'trailing\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: \"\\uZZZZ\"\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: \"\\q\"\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: |0\n      bad\n    status: pending\n",
    "tasks:\n  - id: T-1\n    title: |2\n     underindented\n    status: pending\n",
    "tasks:\n\t- id: T-1\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [T-1]\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [\"unterminated]\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [T-MISSING]\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    depends_on: [T-2]\n  - id: T-2\n    title: B\n    status: pending\n    depends_on: [T-1]\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_base_revision: abc1234\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites: inline_bad\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      not_dash: 1\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      - id: T-0\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      - id: T-0\n        extra: 1\n        revision: 0123456789abcdef0123456789abcdef01234567\n        first_consumer: 0123456789abcdef0123456789abcdef01234567\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      - id: T-0\n        id: T-0\n        revision: 0123456789abcdef0123456789abcdef01234567\n        first_consumer: 0123456789abcdef0123456789abcdef01234567\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      - id: T-0\n        revision: short\n        first_consumer: 0123456789abcdef0123456789abcdef01234567\n",
    "tasks:\n  - id: T-1\n    title: A\n    status: pending\n    git_prerequisites:\n      - id: T-0\n        revision: 0123456789abcdef0123456789abcdef01234567\n        first_consumer: 0123456789abcdef0123456789abcdef01234567\n      - id: T-0\n        revision: 0123456789abcdef0123456789abcdef01234567\n        first_consumer: 0123456789abcdef0123456789abcdef01234567\n",
    "tasks: []\ntrailing_key: 1\n",
    "tasks: []\n  trailing_indented\n",
    "tasks:\n  - id: T-1\n    : missing_key\n",
    "tasks:\n  - id: T-1\n    title:no_space_after_colon\n",
];

fn fuzz_hostile_yaml_and_graphs(seed: u64, valid_yaml: &str) -> (usize, usize) {
    let mut rng = SimRng::from_u64(seed ^ 0x517c_c1b7_2722_0a95);
    let mut yaml_rejected = 0usize;
    for raw in HOSTILE_PLAN_YAMLS {
        if let Err(err) = TaskGraph::from_str(raw)
            && !err.to_string().is_empty()
        {
            yaml_rejected += 1;
        }
    }
    // Seeded random truncation/mutation of valid YAML must never panic.
    let bytes = valid_yaml.as_bytes();
    if bytes.len() > 8 {
        let cut = 1 + rng.next_usize_below(bytes.len() - 1);
        let mut mutated = String::from_utf8_lossy(&bytes[..cut]).into_owned();
        mutated.push_str("\n  - id: bad id!\n    bogus: [");
        if let Err(err) = TaskGraph::from_str(&mutated)
            && !err.to_string().is_empty()
        {
            yaml_rejected += 1;
        }
    }

    let mut graph_rejected = 0usize;
    if let (Ok(t1), Ok(t2), Ok(title)) =
        (TaskId::from_str("T-A"), TaskId::from_str("T-B"), TaskTitle::from_str("Node"))
    {
        if TaskGraph::try_new(vec![
            PlanTask::new(t1.clone(), title.clone(), TaskStatus::Pending),
            PlanTask::new(t1.clone(), title.clone(), TaskStatus::Pending),
        ])
        .is_err()
        {
            graph_rejected += 1;
        }
        if TaskGraph::try_new(vec![
            PlanTask::new(t1.clone(), title.clone(), TaskStatus::Pending)
                .with_depends_on(vec![t2.clone(), t2.clone()]),
            PlanTask::new(t2.clone(), title.clone(), TaskStatus::Pending),
        ])
        .is_err()
        {
            graph_rejected += 1;
        }
        if let Ok(done_only) =
            TaskGraph::try_new(vec![PlanTask::new(t1, title, TaskStatus::Completed)])
            && matches!(
                done_only.compile(PlanFilter::PendingOnly),
                Err(CompileError::EmptySubgraph { .. })
            )
        {
            graph_rejected += 1;
        }
    }

    (yaml_rejected, graph_rejected)
}

fn count_transitive_edges(compiled: &CompiledPlan) -> usize {
    let index_by_id: BTreeMap<&TaskId, usize> =
        compiled.task_order().iter().enumerate().map(|(idx, id)| (id, idx)).collect();
    let mut edges = Vec::new();
    for (dst_idx, task_id) in compiled.task_order().iter().enumerate() {
        if let Some(binding) = compiled.binding_for_task(task_id) {
            for dep_id in binding.depends_on() {
                if let Some(&src_idx) = index_by_id.get(dep_id) {
                    edges.push((src_idx, dst_idx));
                }
            }
        }
    }
    classify_dependency_ports(compiled.task_order().len(), &edges)
        .into_iter()
        .flatten()
        .filter(|&kind| kind == PortKind::Control)
        .count()
}

fn expected_plan_leaves(filtered: &TaskGraph) -> Vec<TaskId> {
    let referenced_deps: BTreeSet<&TaskId> =
        filtered.tasks().iter().flat_map(|task| task.depends_on().iter()).collect();
    filtered
        .tasks()
        .iter()
        .filter(|task| !referenced_deps.contains(task.id()))
        .map(|task| task.id().clone())
        .collect()
}

fn verify_compiled_plan_wiring(
    workflow: &WorkflowNet<CapabilityId, GuardTag>,
    compiled: &CompiledPlan,
    expected_leaves: &[TaskId],
) -> bool {
    let mut place_producer: BTreeMap<PlaceId, TransitionId> = BTreeMap::new();
    for tr in workflow.net().transitions() {
        for &out_place in tr.outputs() {
            if place_producer.insert(out_place, tr.id()).is_some() {
                return false;
            }
        }
    }
    let fork_tr = compiled
        .bindings()
        .values()
        .find(|b| b.kind() == PlanStepKind::PlanFork)
        .map(symbiote_plan::TaskBinding::transition_id);
    if compiled.has_plan_fork() != fork_tr.is_some() {
        return false;
    }

    for task_id in compiled.task_order() {
        let Some(binding) = compiled.binding_for_task(task_id) else {
            return false;
        };
        let Some(transition) = workflow.net().transition(binding.transition_id()) else {
            return false;
        };
        if binding.depends_on().is_empty() {
            let [port] = transition.inputs() else {
                return false;
            };
            if port.kind() != PortKind::Dependency {
                return false;
            }
            let expected_ok = match fork_tr {
                Some(fork_id) => place_producer.get(&port.place()) == Some(&fork_id),
                None => port.place() == workflow.entry(),
            };
            if !expected_ok {
                return false;
            }
        } else {
            if transition.inputs().len() != binding.depends_on().len() {
                return false;
            }
            for (port, dep_id) in transition.inputs().iter().zip(binding.depends_on().iter()) {
                let Some(dep_binding) = compiled.binding_for_task(dep_id) else {
                    return false;
                };
                if port.kind() != PortKind::Dependency
                    || place_producer.get(&port.place()) != Some(&dep_binding.transition_id())
                {
                    return false;
                }
            }
        }
    }

    let expect_join = expected_leaves.len() > 1;
    let join_binding = compiled.bindings().values().find(|b| b.kind() == PlanStepKind::PlanJoin);
    if compiled.has_plan_join() != expect_join || join_binding.is_some() != expect_join {
        return false;
    }
    if let Some(join) = join_binding {
        if join.depends_on() != expected_leaves {
            return false;
        }
        let Some(join_tr) = workflow.net().transition(join.transition_id()) else {
            return false;
        };
        if join_tr.inputs().len() != expected_leaves.len() || join_tr.outputs() != [workflow.exit()]
        {
            return false;
        }
        for (port, leaf_id) in join_tr.inputs().iter().zip(expected_leaves.iter()) {
            let Some(leaf_binding) = compiled.binding_for_task(leaf_id) else {
                return false;
            };
            if port.kind() != PortKind::Dependency
                || place_producer.get(&port.place()) != Some(&leaf_binding.transition_id())
            {
                return false;
            }
        }
    }
    true
}

fn verify_compiled_plan_metadata(graph: &TaskGraph, compiled: &CompiledPlan) -> bool {
    let filtered = graph.filter(compiled.filter());
    if filtered.len() != compiled.task_order().len() {
        return false;
    }
    if filtered.compiled_budget().is_none() {
        return false;
    }
    let filtered_deps: BTreeMap<&TaskId, Vec<TaskId>> =
        filtered.tasks().iter().map(|task| (task.id(), task.depends_on().to_vec())).collect();
    for task_id in compiled.task_order() {
        let Some(binding) = compiled.binding_for_task(task_id) else {
            return false;
        };
        if compiled.binding(binding.capability_id()) != Some(binding)
            || compiled.binding_for_transition(binding.transition_id()) != Some(binding)
            || binding.kind() != PlanStepKind::Task
            || filtered_deps.get(task_id).map(Vec::as_slice) != Some(binding.depends_on())
        {
            return false;
        }
    }
    let expected_leaves = expected_plan_leaves(&filtered);
    verify_compiled_plan_wiring(compiled.workflow(), compiled, &expected_leaves)
}

fn task_output_labels(task_id: &TaskId, task_outputs: usize) -> Vec<String> {
    if task_outputs == 1 {
        vec![format!("task:{}", task_id.as_str())]
    } else {
        (0..task_outputs).map(|idx| format!("task:{}:{idx}", task_id.as_str())).collect()
    }
}

fn verify_final_context_retention(
    compiled: &CompiledPlan,
    final_context_items: &[String],
    task_outputs: usize,
) -> Result<(), OracleError> {
    let synthetic_count = compiled.bindings().len().saturating_sub(compiled.task_order().len());
    let expected_final_len = 1 + compiled.task_order().len() * task_outputs + synthetic_count;
    let final_unique: BTreeSet<&str> = final_context_items.iter().map(String::as_str).collect();
    if final_context_items.len() != expected_final_len
        || final_unique.len() != final_context_items.len()
        || !final_unique.contains("plan-root")
    {
        return Err(OracleError::StateMismatch { field: "plan_final_context_exact_retention" });
    }
    for binding in compiled.bindings().values() {
        if let Some(task_id) = binding.task_id() {
            for label in task_output_labels(task_id, task_outputs) {
                if !final_unique.contains(label.as_str()) {
                    return Err(OracleError::StateMismatch {
                        field: "plan_final_context_missing_task",
                    });
                }
            }
        } else {
            let synth_label = format!("synth:{}", binding.kind().as_str());
            if !final_unique.contains(synth_label.as_str()) {
                return Err(OracleError::StateMismatch {
                    field: "plan_final_context_missing_synth",
                });
            }
        }
    }
    Ok(())
}

fn verify_causal_and_context_retention(
    compiled: &CompiledPlan,
    snapshot: &EventLogSnapshot,
    contexts: &ContextStore<String>,
    final_context_items: &[String],
    task_outputs: usize,
) -> Result<(), OracleError> {
    let mut created: BTreeMap<JobId, (usize, TransitionId)> = BTreeMap::new();
    let mut succeeded_tasks: BTreeMap<&TaskId, (usize, usize, ContextId)> = BTreeMap::new();

    for (pos, event) in snapshot.accepted.iter().enumerate() {
        match event.payload() {
            Fact::JobCreated { job, transition, .. } => {
                created.insert(*job, (pos, *transition));
            }
            Fact::JobRetried { superseded, replacement, .. } => {
                let Some(&entry) = created.get(superseded) else {
                    return Err(OracleError::StateMismatch {
                        field: "plan_retried_superseded_missing",
                    });
                };
                created.insert(*replacement, entry);
            }
            Fact::JobSucceeded { job, output_context_id, .. } => {
                let Some(&(created_pos, transition)) = created.get(job) else {
                    return Err(OracleError::StateMismatch { field: "plan_job_created_missing" });
                };
                if let Some(binding) = compiled.binding_for_transition(transition)
                    && let Some(task_id) = binding.task_id()
                    && succeeded_tasks
                        .insert(task_id, (created_pos, pos, *output_context_id))
                        .is_some()
                {
                    return Err(OracleError::StateMismatch { field: "plan_task_succeeded_twice" });
                }
            }
            _ => {}
        }
    }

    if succeeded_tasks.len() != compiled.task_order().len() {
        return Err(OracleError::StateMismatch { field: "plan_task_completion_count" });
    }

    let mut ancestors_by_task: BTreeMap<&TaskId, BTreeSet<&TaskId>> = BTreeMap::new();
    for task_id in compiled.task_order() {
        let Some(binding) = compiled.binding_for_task(task_id) else {
            return Err(OracleError::StateMismatch { field: "plan_task_binding_missing" });
        };
        let mut ancs = BTreeSet::new();
        for dep_id in binding.depends_on() {
            let _ = ancs.insert(dep_id);
            if let Some(dep_ancs) = ancestors_by_task.get(dep_id) {
                for &anc in dep_ancs {
                    let _ = ancs.insert(anc);
                }
            }
        }
        drop(ancestors_by_task.insert(task_id, ancs));
    }

    for task_id in compiled.task_order() {
        let Some(&(task_created_pos, _, out_ctx_id)) = succeeded_tasks.get(task_id) else {
            return Err(OracleError::StateMismatch { field: "plan_task_missing_success" });
        };
        let Some(out_ctx) = contexts.get(out_ctx_id) else {
            return Err(OracleError::StateMismatch { field: "plan_task_output_context_missing" });
        };
        let items = out_ctx.items();
        let own_labels = task_output_labels(task_id, task_outputs);
        if items.len() < own_labels.len() || items[items.len() - own_labels.len()..] != own_labels {
            return Err(OracleError::StateMismatch { field: "plan_task_output_suffix" });
        }
        let input_items = &items[..items.len() - own_labels.len()];
        let input_unique: BTreeSet<&str> = input_items.iter().map(String::as_str).collect();
        if input_unique.len() != input_items.len() {
            return Err(OracleError::StateMismatch { field: "plan_task_input_duplicate_items" });
        }
        let Some(binding) = compiled.binding_for_task(task_id) else {
            return Err(OracleError::StateMismatch { field: "plan_task_binding_missing" });
        };
        for dep_id in binding.depends_on() {
            let Some(&(_, dep_succ_pos, _)) = succeeded_tasks.get(dep_id) else {
                return Err(OracleError::StateMismatch { field: "plan_dep_missing_success" });
            };
            if dep_succ_pos >= task_created_pos {
                return Err(OracleError::StateMismatch { field: "plan_dep_causal_order" });
            }
        }
        let mut expected_ancestors = BTreeSet::new();
        let _ = expected_ancestors.insert("plan-root".to_owned());
        if compiled.has_plan_fork() {
            let _ = expected_ancestors.insert("synth:plan_fork".to_owned());
        }
        if let Some(ancs) = ancestors_by_task.get(task_id) {
            for &anc in ancs {
                for label in task_output_labels(anc, task_outputs) {
                    let _ = expected_ancestors.insert(label);
                }
            }
        }
        if input_unique.len() != expected_ancestors.len()
            || !expected_ancestors.iter().all(|label| input_unique.contains(label.as_str()))
        {
            return Err(OracleError::StateMismatch { field: "plan_task_input_exact_ancestors" });
        }
    }

    verify_final_context_retention(compiled, final_context_items, task_outputs)
}

#[derive(Debug)]
struct PlanRunMetrics {
    ticks: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
    reports_refused: usize,
    confluence_trials_passed: usize,
    final_context_items: Vec<String>,
}

fn build_plan_worker(
    compiled: &CompiledPlan,
    seed: u64,
    profile: FaultProfile,
    hostile_pct: Percent,
    clean: bool,
    task_outputs: usize,
) -> SimWorker {
    let mut worker = SimWorker::new(SimSeed(seed), profile);
    if !clean {
        worker = worker.with_variable_latency(true).with_hostile_report_pct(hostile_pct);
    }
    for (&cap, binding) in compiled.bindings() {
        let behavior = match binding.task_id() {
            Some(tid) => CapabilityBehavior {
                context_delta: task_output_labels(tid, task_outputs),
                ..CapabilityBehavior::ok(String::new())
            },
            None => CapabilityBehavior::ok(format!("synth:{}", binding.kind().as_str())),
        };
        let _ = worker.register_capability(cap, behavior);
    }
    worker
}

type PlanCoordinator<R> = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    R,
>;

fn finalize_plan_run<R: Ranker>(
    compiled: &CompiledPlan,
    coord: &PlanCoordinator<R>,
    exit_tokens: &[symbiote_kernel::KernelToken],
    seed: u64,
    clean: bool,
    task_outputs: usize,
    metrics: &PlanRunMetrics,
) -> Result<PlanRunMetrics, SimError> {
    let snapshot =
        coord.store().load_snapshot().map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let trials = if clean { 4 } else { 10 };
    let conf = verify_replay_confluence_with_contexts(
        &snapshot,
        coord.contexts(),
        seed ^ 0x2545_f491_4f6c_dd1d,
        trials,
    )
    .map_err(SimError::Oracle)?;
    let final_context_items = exit_tokens
        .first()
        .and_then(|tok| coord.contexts().get(*tok.data()))
        .map_or_default(|c| c.items().to_vec());
    verify_causal_and_context_retention(
        compiled,
        &snapshot,
        coord.contexts(),
        &final_context_items,
        task_outputs,
    )
    .map_err(SimError::Oracle)?;
    Ok(PlanRunMetrics {
        ticks: metrics.ticks,
        crashes_recovered: metrics.crashes_recovered,
        store_faults_recovered: metrics.store_faults_recovered,
        reports_refused: metrics.reports_refused,
        confluence_trials_passed: conf.trials_passed,
        final_context_items,
    })
}

fn recover_plan_coord<R: Ranker + Clone>(
    coord: PlanCoordinator<R>,
    capacity: Capacity,
    ranker: &R,
) -> Result<PlanCoordinator<R>, SimError> {
    let durable_store = coord.store().clone();
    let durable_worker = coord.worker().clone();
    let durable_contexts = coord.contexts().clone();
    drop(coord);
    let recovered = Coordinator::recover(
        durable_store,
        InMemoryPatternCatalog::new(),
        durable_worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, ranker.clone()),
        durable_contexts,
    )
    .map_err(SimError::Runtime)?;
    check_step_invariants_with_contexts(&recovered.view(), recovered.contexts(), capacity)
        .map_err(SimError::Oracle)?;
    check_store_parity(&recovered.view(), recovered.store()).map_err(SimError::Oracle)?;
    Ok(recovered)
}

struct PlanRunOptions {
    seed: u64,
    capacity: Capacity,
    profile: FaultProfile,
    hostile_pct: Percent,
    clean: bool,
    task_outputs: usize,
}

fn handle_retry_evidence<R: Ranker>(
    coord: &mut PlanCoordinator<R>,
    job: JobId,
    evidence_event: symbiote_event_log::EventId,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    let retried = retry_store_write(
        coord,
        |c| c.retry_job(job, evidence_event),
        |c| {
            check_step_invariants_with_contexts(&c.view(), c.contexts(), capacity)?;
            check_store_parity(&c.view(), c.store())
        },
        store_faults_recovered,
    )?;
    if let Fact::JobRetried { superseded, .. } = retried.payload() {
        coord.worker_mut().notify_job_retried(*superseded);
    }
    check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
        .map_err(SimError::Oracle)?;
    check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)
}

fn execute_compiled_plan<R: Ranker + Clone>(
    compiled: &CompiledPlan,
    ranker: &R,
    opts: &PlanRunOptions,
) -> Result<PlanRunMetrics, SimError> {
    let fault_pct = if opts.clean { Percent::ZERO } else { opts.profile.store_fault_pct };
    let store = FaultyEventLogStore::new(SimSeed(opts.seed ^ 0xa54f_f53a_5f1d_36f1), fault_pct);
    let worker = build_plan_worker(
        compiled,
        opts.seed ^ 0x94d0_49bb_1331_11eb,
        opts.profile,
        opts.hostile_pct,
        opts.clean,
        opts.task_outputs,
    );
    let mut coord = Coordinator::new(
        store,
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(opts.capacity, ranker.clone()),
        ContextStore::new(),
    );
    let init = Context::try_new(vec!["plan-root".to_owned()]).unwrap_or_default();
    let mut metrics = PlanRunMetrics {
        ticks: 0,
        crashes_recovered: 0,
        store_faults_recovered: 0,
        reports_refused: 0,
        confluence_trials_passed: 0,
        final_context_items: Vec::new(),
    };
    start_session_with_retries(
        &mut coord,
        SessionId::const_new::<1>(),
        compiled.workflow().clone(),
        init,
        GuardTag::const_new::<1>(),
        opts.capacity,
        &mut metrics.store_faults_recovered,
    )?;

    let mut rng = SimRng::from_u64(opts.seed ^ 0x369d_ea0f_31a5_3f85);
    while metrics.ticks < MAX_PLAN_TICKS {
        let Some(outcome) = step_tick_with_store_parity(
            &mut coord,
            opts.capacity,
            &mut metrics.ticks,
            &mut metrics.store_faults_recovered,
        )?
        else {
            continue;
        };

        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                return finalize_plan_run(
                    compiled,
                    &coord,
                    &exit_tokens,
                    opts.seed,
                    opts.clean,
                    opts.task_outputs,
                    &metrics,
                );
            }
            TickOutcome::Progressed(accepted) => {
                if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload().clone()
                    && coord.view().job(job).is_some_and(|rec| !rec.cancel_requested)
                {
                    handle_retry_evidence(
                        &mut coord,
                        job,
                        accepted.id(),
                        opts.capacity,
                        &mut metrics.store_faults_recovered,
                    )?;
                }
            }
            TickOutcome::ReportRefused { .. } => {
                metrics.reports_refused += 1;
            }
            TickOutcome::Blocked { .. } => {
                let _ = coord.worker_mut().step_delivery();
            }
            TickOutcome::Stuck(_) | TickOutcome::Idle => {
                return Err(SimError::SessionDidNotComplete(outcome.kind()));
            }
        }

        if !opts.clean
            && metrics.crashes_recovered < MAX_PLAN_CRASHES
            && rng.chance_percent(opts.profile.crash_recover_pct.as_u8())
        {
            coord = recover_plan_coord(coord, opts.capacity, ranker)?;
            metrics.crashes_recovered += 1;
        }
    }

    Err(SimError::TickBudgetExceeded { limit: MAX_PLAN_TICKS })
}

fn compile_random_plan_subgraph(
    parsed: &TaskGraph,
    rng: &mut SimRng,
) -> Result<(PlanFilter, CompiledPlan), SimError> {
    let preferred_filter = match rng.next_usize_below(3) {
        0 => PlanFilter::All,
        1 => PlanFilter::Runnable,
        _ => PlanFilter::PendingOnly,
    };
    let (filter, compiled) = match parsed.compile(preferred_filter) {
        Ok(plan) => (preferred_filter, plan),
        Err(CompileError::EmptySubgraph { .. }) => (
            PlanFilter::All,
            parsed.compile(PlanFilter::All).map_err(|_| {
                SimError::Oracle(OracleError::StateMismatch { field: "plan_compile_all" })
            })?,
        ),
        Err(_) => {
            return Err(SimError::Oracle(OracleError::StateMismatch { field: "plan_compile" }));
        }
    };
    if !verify_compiled_plan_metadata(parsed, &compiled) {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "plan_metadata" }));
    }
    Ok((filter, compiled))
}

/// Generate a random acyclic `TaskGraph`, round-trip it through `dag-chart` YAML
/// parsing, fuzz hostile YAML/DAG inputs fail-closed, compile a filtered subgraph
/// into a `WorkflowNet`, execute it under bimodal chaos + differential capacities
/// (`Capacity(1)` vs `Capacity(4)`), and verify `replay_with_contexts` confluence.
///
/// # Errors
///
/// Returns [`SimError`] if generation, YAML round-trip, compilation, runtime
/// invariants, differential capacity parity, or replay confluence fail.
pub fn run_plan_to_petri_chaos(seed: u64) -> Result<PlanChaosReport, SimError> {
    let graph =
        generate_random_task_graph(seed).ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    let yaml_text = render_task_graph_yaml(&graph, seed);
    let plan_yaml = PlanYaml::try_new(yaml_text.clone())
        .map_err(|_| SimError::SessionDidNotComplete(TickKind::Idle))?;
    let parsed = parse_plan_yaml(&plan_yaml)
        .map_err(|_| SimError::Oracle(OracleError::StateMismatch { field: "plan_yaml_parse" }))?;
    let from_yaml = TaskGraph::from_yaml(&plan_yaml)
        .map_err(|_| SimError::Oracle(OracleError::StateMismatch { field: "plan_from_yaml" }))?;
    if parsed != graph || from_yaml != graph {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "plan_yaml_round_trip_equality",
        }));
    }
    if !verify_folded_block_scalar_fixtures() {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "plan_folded_block_scalar_fixtures",
        }));
    }

    let (yaml_faults_rejected, graph_faults_rejected) =
        fuzz_hostile_yaml_and_graphs(seed, &yaml_text);

    let mut rng = SimRng::from_u64(seed ^ 0x6a09_e667_f3bc_c908);
    let (filter, compiled) = compile_random_plan_subgraph(&parsed, &mut rng)?;

    let profile = FaultProfile::sample_bimodal(&mut rng);
    let hostile_pct = Percent::sample_bimodal(&mut rng);
    let chaos_cap = if rng.chance_percent(50) {
        Capacity::const_new::<1>()
    } else {
        Capacity::const_new::<4>()
    };
    let ref_cap = if chaos_cap == Capacity::const_new::<1>() {
        Capacity::const_new::<4>()
    } else {
        Capacity::const_new::<1>()
    };

    let chaos_run = execute_compiled_plan(
        &compiled,
        &CausalFifoRanker,
        &PlanRunOptions {
            seed,
            capacity: chaos_cap,
            profile,
            hostile_pct,
            clean: false,
            task_outputs: 1,
        },
    )?;
    let ref_run = execute_compiled_plan(
        &compiled,
        &CapabilityPriorityRanker,
        &PlanRunOptions {
            seed,
            capacity: ref_cap,
            profile: FaultProfile::clean(),
            hostile_pct: Percent::ZERO,
            clean: true,
            task_outputs: 1,
        },
    )?;

    if chaos_run.final_context_items != ref_run.final_context_items {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "plan_differential_capacity_context",
        }));
    }

    Ok(PlanChaosReport {
        seed: SimSeed(seed),
        filter,
        total_tasks: parsed.len(),
        compiled_tasks: compiled.task_order().len(),
        has_plan_fork: compiled.has_plan_fork(),
        has_plan_join: compiled.has_plan_join(),
        transitive_edges: count_transitive_edges(&compiled),
        ticks: chaos_run.ticks,
        crashes_recovered: chaos_run.crashes_recovered,
        store_faults_recovered: chaos_run.store_faults_recovered,
        reports_refused: chaos_run.reports_refused,
        confluence_trials_passed: chaos_run.confluence_trials_passed
            + ref_run.confluence_trials_passed,
        yaml_faults_rejected,
        graph_faults_rejected,
        differential_capacity_verified: true,
        final_context_items: chaos_run.final_context_items,
    })
}

#[cfg(test)]
mod tests {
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
        ) -> Option<
            symbiote_petri::WorkflowNet<symbiote_kernel::CapabilityId, symbiote_petri::GuardTag>,
        > {
            use symbiote_petri::{PetriNet, PlaceId, Transition, WorkflowNet};

            let tr_old =
                compiled.binding_for_task(&TaskId::from_str(old_producer).ok()?)?.transition_id();
            let tr_new =
                compiled.binding_for_task(&TaskId::from_str(new_producer).ok()?)?.transition_id();
            let tr_dst =
                compiled.binding_for_task(&TaskId::from_str(consumer).ok()?)?.transition_id();
            let orig_wf = compiled.workflow();
            let dst_in = orig_wf.net().transition(tr_dst)?.inputs()[0].place();
            let mut mutated_trs = Vec::new();
            for tr in orig_wf.net().transitions() {
                if tr.id() == tr_old {
                    let outs: Vec<PlaceId> =
                        tr.outputs().iter().copied().filter(|&p| p != dst_in).collect();
                    let cap = compiled.binding_for_transition(tr.id())?.capability_id();
                    mutated_trs.push(
                        Transition::try_atomic(tr.id(), tr.inputs().to_vec(), outs, cap).ok()?,
                    );
                } else if tr.id() == tr_new {
                    let mut outs = tr.outputs().to_vec();
                    outs.push(dst_in);
                    let cap = compiled.binding_for_transition(tr.id())?.capability_id();
                    mutated_trs.push(
                        Transition::try_atomic(tr.id(), tr.inputs().to_vec(), outs, cap).ok()?,
                    );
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
                        TickOutcome::Stuck(_) | TickOutcome::Idle => break,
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
                Coordinator, DeterministicEnv, ExpansionProposal, InMemoryEventLogStore,
                TickOutcome,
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
                let cap_a =
                    compiled.binding_for_task(&TaskId::from_str("T-00").ok()?)?.capability_id();
                let cap_b =
                    compiled.binding_for_task(&TaskId::from_str("T-01").ok()?)?.capability_id();
                let cap_c =
                    compiled.binding_for_task(&TaskId::from_str("T-02").ok()?)?.capability_id();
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
                        TickOutcome::Stuck(_) | TickOutcome::Idle => break,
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

        #[test]
        fn live_repository_plan_yaml_executes_without_context_explosion_across_capacities() {
            let plan_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plan.yaml");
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
                                | symbiote_plan::CompileError::TransitionLimitExceeded {
                                    ..
                                }
                                | symbiote_plan::CompileError::InputPortLimitExceeded {
                                    ..
                                }
                                | symbiote_plan::CompileError::OutputPortLimitExceeded {
                                    ..
                                }),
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
                                assert!(!super::super::verify_compiled_plan_wiring(
                                    &mutated_wf,
                                    &compiled,
                                    &expected_leaves,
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
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_plan::PlanFilter;

    use super::{generate_random_task_graph, render_task_graph_yaml, run_plan_to_petri_chaos};

    mod run_plan_to_petri_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn is_seed_deterministic_and_capacity_equivalent(seed in any::<u64>()) {
                let first = run_plan_to_petri_chaos(seed);
                let second = run_plan_to_petri_chaos(seed);
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok(), "seed {seed} failed: {first:?}");
            }

            #[test]
            fn generated_task_graph_round_trips_yaml_and_compiles_cleanly(
                graph_seed in any::<u64>(),
                filter_idx in 0usize..3,
                render_seed in any::<u64>(),
            ) {
                let filter = match filter_idx {
                    0 => PlanFilter::All,
                    1 => PlanFilter::Runnable,
                    _ => PlanFilter::PendingOnly,
                };
                if let Some(graph) = generate_random_task_graph(graph_seed) {
                    let yaml = render_task_graph_yaml(&graph, render_seed);
                    let parsed: Result<symbiote_plan::TaskGraph, _> = yaml.parse();
                    prop_assert!(parsed.is_ok(), "generated yaml failed parse: {parsed:?}");
                    if let Ok(parsed_graph) = parsed {
                        prop_assert_eq!(&parsed_graph, &graph);
                        let filtered = parsed_graph.filter(filter);
                        let compiled = parsed_graph.compile(filter);
                        prop_assert_eq!(compiled.is_ok(), !filtered.is_empty());
                        if filter == PlanFilter::All {
                            prop_assert!(compiled.is_ok());
                        }
                    }
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn shared_arb_task_graph_round_trips_rich_yaml_and_compiles(
                graph in symbiote_plan::arb_task_graph(8),
                filter in symbiote_plan::arb_plan_filter(),
                render_seed in any::<u64>(),
            ) {
                let yaml = render_task_graph_yaml(&graph, render_seed);
                let parsed: Result<symbiote_plan::TaskGraph, _> = yaml.parse();
                prop_assert!(parsed.is_ok(), "shared arb_task_graph yaml failed parse: {parsed:?}");
                if let Ok(parsed_graph) = parsed {
                    prop_assert_eq!(&parsed_graph, &graph);
                    let compiled = parsed_graph.compile(filter);
                    prop_assert_eq!(compiled.is_ok(), !parsed_graph.filter(filter).is_empty());
                }
            }
        }
    }
}
