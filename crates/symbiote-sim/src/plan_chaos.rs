//! Plan-to-Petri deterministic simulation chaos scenario: randomized acyclic
//! `TaskGraph` generation, YAML serialization/parsing round-trips, hostile YAML
//! fuzzing, `WorkflowNet` compilation, bimodal runtime chaos, differential
//! capacity verification, and context-verified replay confluence.

use core::fmt::Write as _;
use core::str::FromStr;
use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::{ContextId, ContextStore};
use symbiote_kernel::{CapabilityId, Fact, JobId, SessionId};
use symbiote_petri::{GuardTag, PlaceId, PortKind, TransitionId, WorkflowNet};
use symbiote_plan::{
    CompileError, CompiledPlan, PlanFilter, PlanStepKind, PlanTask, PlanYaml, TaskAssignee,
    TaskBranch, TaskDescription, TaskGraph, TaskId, TaskStatus, TaskTitle, TaskWorktreePath,
    classify_dependency_ports, parse_plan_yaml,
};
use symbiote_runtime::{Coordinator, DeterministicEnv, EventLogSnapshot, TickKind};
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, Ranker, SchedulerPolicy,
};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::OracleError;
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::{
    FaultyEventLogStore, SimTickStep, all_true, drive_ticks_until_done_dyn, ensure_oracle,
    load_and_verify_confluence_with_contexts, notify_retried_worker,
    retry_coord_write_with_contexts, start_session_with_retries, step_sim_tick_with_store_parity,
    verify_coord_step_with_contexts_and_parity,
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
    (0..task_count)
        .try_for_each(|i| {
            let mut deps = Vec::new();
            (0..i)
                .try_for_each(|j| {
                    if deps.len() < 3 && rng.chance_percent(density_pct) {
                        TaskId::from_str(&format!("T-{j:02}")).ok().map(|dep| {
                            deps.push(dep);
                        })
                    } else {
                        Some(())
                    }
                })
                .and_then(|()| {
                    TaskId::from_str(&format!("T-{i:02}"))
                        .ok()
                        .zip(TaskTitle::from_str(&format!("Plan task {i}")).ok())
                        .map(|(id, title)| {
                            // Guarantee at least one Pending root so PendingOnly and Runnable filters frequently hit.
                            let status = if i == 0 && rng.chance_percent(70) {
                                TaskStatus::Pending
                            } else {
                                status_pool[rng.next_usize_below(status_pool.len())]
                            };
                            let mut task = PlanTask::new(id, title, status).with_depends_on(deps);
                            if rng.chance_percent(50) {
                                task = TaskDescription::from_str(&format!(
                                    "Execute step {i}\nverify output"
                                ))
                                .into_iter()
                                .fold(task, PlanTask::with_description);
                            }
                            if rng.chance_percent(45) {
                                task = TaskBranch::from_str(&format!("dkubb/add/plan-t-{i:02}"))
                                    .into_iter()
                                    .fold(task, PlanTask::with_git_branch);
                            }
                            if rng.chance_percent(40) {
                                task =
                                    TaskWorktreePath::from_str(&format!("worktrees/plan-{i:02}"))
                                        .into_iter()
                                        .fold(task, PlanTask::with_git_worktree_path);
                            }
                            if rng.chance_percent(40) {
                                task = TaskAssignee::from_str(&format!("worker-{i}"))
                                    .into_iter()
                                    .fold(task, PlanTask::with_assignee);
                            }
                            tasks.push(task);
                        })
                })
        })
        .and_then(|()| {
            if rng.chance_percent(50) {
                rng.shuffle(&mut tasks);
            }
            TaskGraph::try_new(tasks).ok()
        })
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

fn is_forbidden_yaml_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{0000}'..='\u{0008}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000E}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

fn contains_forbidden_yaml_control(raw: &str) -> bool {
    raw.chars().any(is_forbidden_yaml_control)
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
            other if is_forbidden_yaml_control(other) => {
                let _ = write!(out, "\\u{:04X}", u32::from(other));
            }
            other => out.push(other),
        }
    }
    out
}

fn is_safe_plain_scalar(raw: &str) -> bool {
    all_true(&[
        !is_yaml_null_token(raw),
        raw != "...",
        !raw.starts_with([
            '\'', '"', '|', '>', '[', ']', '{', '}', ',', '&', '*', '!', '?', '-', ':', '#', '%',
            '@', '`',
        ]),
        !raw.contains(": "),
        !raw.contains(":\t"),
        !raw.contains(" #"),
        !raw.contains("\t#"),
        !raw.ends_with(':'),
        !raw.contains(['\n', '\r']),
        !contains_forbidden_yaml_control(raw),
    ])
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
    } else if choice == 1 && !contains_forbidden_yaml_control(title) {
        let _ = writeln!(out, "    title: '{}' # single quoted", escape_single_quoted(title));
    } else if choice == 2 {
        let _ = writeln!(out, "    title: \"{}\" # double quoted", escape_double_quoted(title));
    } else {
        let _ = writeln!(out, "    title:");
        let _ = writeln!(out, "      \"{}\"", escape_double_quoted(title));
    }
}

fn render_task_description(out: &mut String, desc: &str, idx: usize, rng: &mut SimRng) {
    // Double-quote descriptions containing carriage returns or forbidden YAML
    // 1.2 control characters / Unicode line separators so raw controls are
    // escaped cleanly and round-trip equality (`parsed == original`) holds
    // exactly.
    if desc.contains('\r') || contains_forbidden_yaml_control(desc) {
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
    fixtures.iter().all(|&(yaml, expected_desc)| {
        TaskGraph::from_str(yaml).is_ok_and(|parsed| {
            parsed.tasks().first().and_then(|t| t.description()).map(TaskDescription::as_str)
                == Some(expected_desc)
        })
    })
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
    let mut yaml_rejected = HOSTILE_PLAN_YAMLS
        .iter()
        .filter(|raw| TaskGraph::from_str(raw).is_err_and(|err| !err.to_string().is_empty()))
        .count();
    // Seeded random truncation/mutation of valid YAML must never panic.
    let bytes = valid_yaml.as_bytes();
    let cut = 1 + rng.next_usize_below(bytes.len().saturating_sub(1).max(1));
    let mut mutated = String::from_utf8_lossy(&bytes[..cut.min(bytes.len())]).into_owned();
    mutated.push_str("\n  - id: bad id!\n    bogus: [");
    yaml_rejected +=
        usize::from(TaskGraph::from_str(&mutated).is_err_and(|err| !err.to_string().is_empty()));

    let graph_rejected = TaskId::from_str("T-A")
        .ok()
        .zip(TaskId::from_str("T-B").ok())
        .zip(TaskTitle::from_str("Node").ok())
        .map_or(0, |((t1, t2), title)| {
            let dup_id = TaskGraph::try_new(vec![
                PlanTask::new(t1.clone(), title.clone(), TaskStatus::Pending),
                PlanTask::new(t1.clone(), title.clone(), TaskStatus::Pending),
            ])
            .is_err();
            let dup_dep = TaskGraph::try_new(vec![
                PlanTask::new(t1.clone(), title.clone(), TaskStatus::Pending)
                    .with_depends_on(vec![t2.clone(), t2.clone()]),
                PlanTask::new(t2, title.clone(), TaskStatus::Pending),
            ])
            .is_err();
            let empty_sub =
                TaskGraph::try_new(vec![PlanTask::new(t1, title, TaskStatus::Completed)])
                    .is_ok_and(|done_only| {
                        matches!(
                            done_only.compile(PlanFilter::PendingOnly),
                            Err(CompileError::EmptySubgraph { .. })
                        )
                    });
            usize::from(dup_id) + usize::from(dup_dep) + usize::from(empty_sub)
        });

    (yaml_rejected, graph_rejected)
}

fn count_transitive_edges(compiled: &CompiledPlan) -> usize {
    let index_by_id: BTreeMap<&TaskId, usize> =
        compiled.task_order().iter().enumerate().map(|(idx, id)| (id, idx)).collect();
    let mut edges = Vec::new();
    for (dst_idx, task_id) in compiled.task_order().iter().enumerate() {
        let _ = compiled.binding_for_task(task_id).map(|binding| {
            for dep_id in binding.depends_on() {
                edges.extend(index_by_id.get(dep_id).map(|&src_idx| (src_idx, dst_idx)));
            }
        });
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

fn ensure_plan_state(ok: bool, field: &'static str) -> Result<(), OracleError> {
    if ok { Ok(()) } else { Err(OracleError::StateMismatch { field }) }
}

fn verify_compiled_plan_wiring(
    workflow: &WorkflowNet<CapabilityId, GuardTag>,
    compiled: &CompiledPlan,
    expected_leaves: &[TaskId],
) -> bool {
    let mut place_producer: BTreeMap<PlaceId, TransitionId> = BTreeMap::new();
    let mut unique_producers = true;
    for tr in workflow.net().transitions() {
        for &out_place in tr.outputs() {
            unique_producers =
                all_true(&[unique_producers, place_producer.insert(out_place, tr.id()).is_none()]);
        }
    }
    let fork_tr = compiled
        .bindings()
        .values()
        .find(|b| b.kind() == PlanStepKind::PlanFork)
        .map(symbiote_plan::TaskBinding::transition_id);
    let fork_ok = compiled.has_plan_fork() == fork_tr.is_some();

    let tasks_ok = compiled.task_order().iter().all(|task_id| {
        compiled
            .binding_for_task(task_id)
            .and_then(|binding| {
                workflow.net().transition(binding.transition_id()).map(|tr| (binding, tr))
            })
            .is_some_and(|(binding, transition)| {
                if binding.depends_on().is_empty() {
                    transition
                        .inputs()
                        .first()
                        .filter(|_| transition.inputs().len() == 1)
                        .is_some_and(|port| {
                            let expected_ok = match fork_tr {
                                Some(fork_id) => {
                                    place_producer.get(&port.place()) == Some(&fork_id)
                                }
                                None => port.place() == workflow.entry(),
                            };
                            all_true(&[port.kind() == PortKind::Dependency, expected_ok])
                        })
                } else {
                    let deps_ok = transition.inputs().iter().zip(binding.depends_on().iter()).all(
                        |(port, dep_id)| {
                            compiled.binding_for_task(dep_id).is_some_and(|dep_binding| {
                                all_true(&[
                                    port.kind() == PortKind::Dependency,
                                    place_producer.get(&port.place())
                                        == Some(&dep_binding.transition_id()),
                                ])
                            })
                        },
                    );
                    all_true(&[transition.inputs().len() == binding.depends_on().len(), deps_ok])
                }
            })
    });

    let expect_join = expected_leaves.len() > 1;
    let join_binding = compiled.bindings().values().find(|b| b.kind() == PlanStepKind::PlanJoin);
    let join_flag_ok =
        all_true(&[compiled.has_plan_join() == expect_join, join_binding.is_some() == expect_join]);
    let join_ok = join_binding.is_none_or(|join| {
        workflow.net().transition(join.transition_id()).is_some_and(|join_tr| {
            let leaves_ok =
                join_tr.inputs().iter().zip(expected_leaves.iter()).all(|(port, leaf_id)| {
                    compiled.binding_for_task(leaf_id).is_some_and(|leaf_binding| {
                        all_true(&[
                            port.kind() == PortKind::Dependency,
                            place_producer.get(&port.place())
                                == Some(&leaf_binding.transition_id()),
                        ])
                    })
                });
            all_true(&[
                join.depends_on() == expected_leaves,
                join_tr.inputs().len() == expected_leaves.len(),
                join_tr.outputs() == [workflow.exit()],
                leaves_ok,
            ])
        })
    });

    all_true(&[unique_producers, fork_ok, tasks_ok, join_flag_ok, join_ok])
}

fn verify_compiled_plan_metadata(graph: &TaskGraph, compiled: &CompiledPlan) -> bool {
    let filtered = graph.filter(compiled.filter());
    let filtered_deps: BTreeMap<&TaskId, Vec<TaskId>> =
        filtered.tasks().iter().map(|task| (task.id(), task.depends_on().to_vec())).collect();
    let bindings_ok = compiled.task_order().iter().all(|task_id| {
        compiled.binding_for_task(task_id).is_some_and(|binding| {
            all_true(&[
                compiled.binding(binding.capability_id()) == Some(binding),
                compiled.binding_for_transition(binding.transition_id()) == Some(binding),
                binding.kind() == PlanStepKind::Task,
                filtered_deps.get(task_id).map(Vec::as_slice) == Some(binding.depends_on()),
            ])
        })
    });
    let expected_leaves = expected_plan_leaves(&filtered);
    all_true(&[
        filtered.len() == compiled.task_order().len(),
        filtered.compiled_budget().is_some(),
        bindings_ok,
        verify_compiled_plan_wiring(compiled.workflow(), compiled, &expected_leaves),
    ])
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
    ensure_plan_state(
        all_true(&[
            final_context_items.len() == expected_final_len,
            final_unique.len() == final_context_items.len(),
            final_unique.contains("plan-root"),
        ]),
        "plan_final_context_exact_retention",
    )
    .and_then(|()| {
        compiled.bindings().values().try_for_each(|binding| {
            if let Some(task_id) = binding.task_id() {
                let labels = task_output_labels(task_id, task_outputs);
                ensure_plan_state(
                    labels.iter().all(|label| final_unique.contains(label.as_str())),
                    "plan_final_context_missing_task",
                )
            } else {
                let synth_label = format!("synth:{}", binding.kind().as_str());
                ensure_plan_state(
                    final_unique.contains(synth_label.as_str()),
                    "plan_final_context_missing_synth",
                )
            }
        })
    })
}

fn collect_succeeded_tasks<'a>(
    compiled: &'a CompiledPlan,
    snapshot: &EventLogSnapshot,
) -> Result<BTreeMap<&'a TaskId, (usize, usize, ContextId)>, OracleError> {
    let mut created: BTreeMap<JobId, (usize, TransitionId)> = BTreeMap::new();
    let mut succeeded_tasks: BTreeMap<&'a TaskId, (usize, usize, ContextId)> = BTreeMap::new();

    snapshot
        .accepted
        .iter()
        .enumerate()
        .try_for_each(|(pos, event)| match event.payload() {
            Fact::JobCreated { job, transition, .. } => {
                let _ = created.insert(*job, (pos, *transition));
                Ok(())
            }
            Fact::JobRetried { superseded, replacement, .. } => created
                .get(superseded)
                .copied()
                .ok_or(OracleError::StateMismatch { field: "plan_retried_superseded_missing" })
                .map(|entry| {
                    let _ = created.insert(*replacement, entry);
                }),
            Fact::JobSucceeded { job, output_context_id, .. } => created
                .get(job)
                .copied()
                .ok_or(OracleError::StateMismatch { field: "plan_job_created_missing" })
                .and_then(|(created_pos, transition)| {
                    let duplicate = compiled
                        .binding_for_transition(transition)
                        .and_then(symbiote_plan::TaskBinding::task_id)
                        .is_some_and(|task_id| {
                            succeeded_tasks
                                .insert(task_id, (created_pos, pos, *output_context_id))
                                .is_some()
                        });
                    ensure_plan_state(!duplicate, "plan_task_succeeded_twice")
                }),
            Fact::SessionStarted { .. }
            | Fact::CompositeEntered { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. } => Ok(()),
        })
        .map(|()| succeeded_tasks)
}

fn verify_single_task_causal_and_context(
    compiled: &CompiledPlan,
    task_id: &TaskId,
    succeeded_tasks: &BTreeMap<&TaskId, (usize, usize, symbiote_context::ContextId)>,
    ancestors_by_task: &BTreeMap<&TaskId, BTreeSet<&TaskId>>,
    contexts: &ContextStore<String>,
    task_outputs: usize,
) -> Result<(), OracleError> {
    succeeded_tasks
        .get(task_id)
        .copied()
        .ok_or(OracleError::StateMismatch { field: "plan_task_missing_success" })
        .and_then(|(task_created_pos, _, out_ctx_id)| {
            contexts
                .get(out_ctx_id)
                .ok_or(OracleError::StateMismatch { field: "plan_task_output_context_missing" })
                .and_then(|out_ctx| {
                    let items = out_ctx.items();
                    let own_labels = task_output_labels(task_id, task_outputs);
                    let suffix_ok = items
                        .len()
                        .checked_sub(own_labels.len())
                        .is_some_and(|start| items[start..] == own_labels);
                    ensure_plan_state(suffix_ok, "plan_task_output_suffix").and_then(|()| {
                        let input_items = &items[..items.len() - own_labels.len()];
                        let input_unique: BTreeSet<&str> =
                            input_items.iter().map(String::as_str).collect();
                        ensure_plan_state(
                            input_unique.len() == input_items.len(),
                            "plan_task_input_duplicate_items",
                        )
                        .and_then(|()| {
                            compiled
                                .binding_for_task(task_id)
                                .ok_or(OracleError::StateMismatch {
                                    field: "plan_task_binding_missing",
                                })
                                .and_then(|binding| {
                                    binding.depends_on().iter().try_for_each(|dep_id| {
                                        succeeded_tasks
                                            .get(dep_id)
                                            .copied()
                                            .ok_or(OracleError::StateMismatch {
                                                field: "plan_dep_missing_success",
                                            })
                                            .and_then(|(_, dep_succ_pos, _)| {
                                                ensure_plan_state(
                                                    dep_succ_pos < task_created_pos,
                                                    "plan_dep_causal_order",
                                                )
                                            })
                                    })
                                })
                        })
                        .and_then(|()| {
                            let mut expected_ancestors = BTreeSet::new();
                            let _ = expected_ancestors.insert("plan-root".to_owned());
                            if compiled.has_plan_fork() {
                                let _ = expected_ancestors.insert("synth:plan_fork".to_owned());
                            }
                            for &anc in ancestors_by_task.get(task_id).into_iter().flatten() {
                                expected_ancestors.extend(task_output_labels(anc, task_outputs));
                            }
                            ensure_plan_state(
                                all_true(&[
                                    input_unique.len() == expected_ancestors.len(),
                                    expected_ancestors
                                        .iter()
                                        .all(|label| input_unique.contains(label.as_str())),
                                ]),
                                "plan_task_input_exact_ancestors",
                            )
                        })
                    })
                })
        })
}

fn verify_causal_and_context_retention(
    compiled: &CompiledPlan,
    snapshot: &EventLogSnapshot,
    contexts: &ContextStore<String>,
    final_context_items: &[String],
    task_outputs: usize,
) -> Result<(), OracleError> {
    collect_succeeded_tasks(compiled, snapshot).and_then(|succeeded_tasks| {
        ensure_plan_state(
            succeeded_tasks.len() == compiled.task_order().len(),
            "plan_task_completion_count",
        )
        .and_then(|()| {
            let mut ancestors_by_task: BTreeMap<&TaskId, BTreeSet<&TaskId>> = BTreeMap::new();
            compiled
                .task_order()
                .iter()
                .try_for_each(|task_id| {
                    compiled
                        .binding_for_task(task_id)
                        .ok_or(OracleError::StateMismatch { field: "plan_task_binding_missing" })
                        .map(|binding| {
                            let mut ancs = BTreeSet::new();
                            for dep_id in binding.depends_on() {
                                let _ = ancs.insert(dep_id);
                                ancs.extend(
                                    ancestors_by_task.get(dep_id).into_iter().flatten().copied(),
                                );
                            }
                            drop(ancestors_by_task.insert(task_id, ancs));
                        })
                })
                .and_then(|()| {
                    compiled.task_order().iter().try_for_each(|task_id| {
                        verify_single_task_causal_and_context(
                            compiled,
                            task_id,
                            &succeeded_tasks,
                            &ancestors_by_task,
                            contexts,
                            task_outputs,
                        )
                    })
                })
                .and_then(|()| {
                    verify_final_context_retention(compiled, final_context_items, task_outputs)
                })
        })
    })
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
    let trials = if clean { 4 } else { 10 };
    load_and_verify_confluence_with_contexts(
        coord.store(),
        coord.contexts(),
        seed ^ 0x2545_f491_4f6c_dd1d,
        trials,
    )
    .and_then(|(snapshot, conf)| {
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
        .map_err(SimError::Oracle)
        .map(|()| PlanRunMetrics {
            ticks: metrics.ticks,
            crashes_recovered: metrics.crashes_recovered,
            store_faults_recovered: metrics.store_faults_recovered,
            reports_refused: metrics.reports_refused,
            confluence_trials_passed: conf.trials_passed,
            final_context_items,
        })
    })
}

fn recover_plan_coord<R: Ranker + Clone>(
    coord: &mut PlanCoordinator<R>,
    capacity: Capacity,
    ranker: &R,
) -> Result<(), SimError> {
    let durable_store = coord.store().clone();
    let durable_worker = coord.worker().clone();
    let durable_contexts = coord.contexts().clone();
    Coordinator::recover(
        durable_store,
        InMemoryPatternCatalog::new(),
        durable_worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, ranker.clone()),
        durable_contexts,
    )
    .map_err(SimError::Runtime)
    .and_then(|recovered| {
        verify_coord_step_with_contexts_and_parity(&recovered, capacity)
            .map_err(SimError::Oracle)
            .map(|()| {
                *coord = recovered;
            })
    })
}

struct PlanRunOptions {
    seed: u64,
    capacity: Capacity,
    profile: FaultProfile,
    hostile_pct: Percent,
    clean: bool,
    task_outputs: usize,
    max_ticks: usize,
}

fn handle_retry_evidence<R: Ranker>(
    coord: &mut PlanCoordinator<R>,
    job: JobId,
    evidence_event: symbiote_event_log::EventId,
    capacity: Capacity,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    retry_coord_write_with_contexts(
        coord,
        capacity,
        |c| c.retry_job(job, evidence_event),
        store_faults_recovered,
    )
    .and_then(|retried| {
        notify_retried_worker(coord.worker_mut(), retried.payload());
        verify_coord_step_with_contexts_and_parity(coord, capacity).map_err(SimError::Oracle)
    })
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
    let init = sim_context!("plan-root");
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
    )
    .and_then(|()| {
        let mut rng = SimRng::from_u64(opts.seed ^ 0x369d_ea0f_31a5_3f85);
        let mut ticks = 0usize;
        let mut completed_tokens = Vec::new();
        drive_ticks_until_done_dyn(&mut ticks, opts.max_ticks, &mut |tick_count| {
            step_compiled_plan_tick(
                &mut coord,
                ranker,
                opts,
                tick_count,
                &mut rng,
                &mut metrics,
                &mut completed_tokens,
            )
        })
        .and_then(|()| {
            metrics.ticks = ticks;
            finalize_plan_run(
                compiled,
                &coord,
                &completed_tokens,
                opts.seed,
                opts.clean,
                opts.task_outputs,
                &metrics,
            )
        })
    })
}

fn step_compiled_plan_tick<R: Ranker + Clone>(
    coord: &mut PlanCoordinator<R>,
    ranker: &R,
    opts: &PlanRunOptions,
    tick_count: &mut usize,
    rng: &mut SimRng,
    metrics: &mut PlanRunMetrics,
    completed_tokens: &mut Vec<symbiote_kernel::KernelToken>,
) -> Result<bool, SimError> {
    step_sim_tick_with_store_parity(
        coord,
        opts.capacity,
        tick_count,
        &mut metrics.store_faults_recovered,
        false,
        Some(&mut metrics.reports_refused),
    )
    .and_then(|step| {
        let action = match step {
            SimTickStep::Completed(exit_tokens) => {
                *completed_tokens = exit_tokens;
                return Ok(true);
            }
            SimTickStep::Continue => Ok(()),
            SimTickStep::Progressed(accepted) => {
                if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload().clone() {
                    handle_retry_evidence(
                        coord,
                        job,
                        accepted.id(),
                        opts.capacity,
                        &mut metrics.store_faults_recovered,
                    )
                } else {
                    Ok(())
                }
            }
            SimTickStep::Blocked(_, _) => {
                let _ = coord.worker_mut().step_delivery();
                Ok(())
            }
        };
        action.and_then(|()| {
            if !opts.clean
                && metrics.crashes_recovered < MAX_PLAN_CRASHES
                && rng.chance_percent(opts.profile.crash_recover_pct.as_u8())
            {
                recover_plan_coord(coord, opts.capacity, ranker).map(|()| {
                    metrics.crashes_recovered += 1;
                    false
                })
            } else {
                Ok(false)
            }
        })
    })
}

fn resolve_plan_compile_result(
    parsed: &TaskGraph,
    preferred_filter: PlanFilter,
    result: Result<CompiledPlan, CompileError>,
) -> Result<(PlanFilter, CompiledPlan), SimError> {
    match result {
        Ok(plan) => Ok((preferred_filter, plan)),
        Err(CompileError::EmptySubgraph { .. }) => parsed
            .compile(PlanFilter::All)
            .ok()
            .ok_or(SimError::Oracle(OracleError::StateMismatch { field: "plan_compile_all" }))
            .map(|plan| (PlanFilter::All, plan)),
        Err(_) => Err(SimError::Oracle(OracleError::StateMismatch { field: "plan_compile" })),
    }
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
    resolve_plan_compile_result(parsed, preferred_filter, parsed.compile(preferred_filter))
        .and_then(|(filter, compiled)| {
            ensure_oracle(verify_compiled_plan_metadata(parsed, &compiled), "plan_metadata")
                .map(|()| (filter, compiled))
        })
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
    generate_random_task_graph(seed)
        .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
        .and_then(|graph| {
            let yaml_text = render_task_graph_yaml(&graph, seed);
            PlanYaml::try_new(yaml_text.clone())
                .ok()
                .ok_or(SimError::SessionDidNotComplete(TickKind::Idle))
                .and_then(|plan_yaml| {
                    parse_plan_yaml(&plan_yaml)
                        .ok()
                        .ok_or(SimError::Oracle(OracleError::StateMismatch {
                            field: "plan_yaml_parse",
                        }))
                        .and_then(|parsed| {
                            TaskGraph::from_yaml(&plan_yaml)
                                .ok()
                                .ok_or(SimError::Oracle(OracleError::StateMismatch {
                                    field: "plan_from_yaml",
                                }))
                                .and_then(|from_yaml| {
                                    ensure_oracle(
                                        all_true(&[parsed == graph, from_yaml == graph]),
                                        "plan_yaml_round_trip_equality",
                                    )
                                    .and_then(|()| {
                                        ensure_oracle(
                                            verify_folded_block_scalar_fixtures(),
                                            "plan_folded_block_scalar_fixtures",
                                        )
                                    })
                                    .and_then(|()| {
                                        let (yaml_faults_rejected, graph_faults_rejected) =
                                            fuzz_hostile_yaml_and_graphs(seed, &yaml_text);

                                        let mut rng =
                                            SimRng::from_u64(seed ^ 0x6a09_e667_f3bc_c908);
                                        compile_random_plan_subgraph(&parsed, &mut rng).and_then(
                                            |(filter, compiled)| {
                                                execute_differential_plan_runs(
                                                    seed,
                                                    &parsed,
                                                    filter,
                                                    &compiled,
                                                    yaml_faults_rejected,
                                                    graph_faults_rejected,
                                                    &mut rng,
                                                )
                                            },
                                        )
                                    })
                                })
                        })
                })
        })
}

fn execute_differential_plan_runs(
    seed: u64,
    parsed: &TaskGraph,
    filter: PlanFilter,
    compiled: &CompiledPlan,
    yaml_faults_rejected: usize,
    graph_faults_rejected: usize,
    rng: &mut SimRng,
) -> Result<PlanChaosReport, SimError> {
    let profile = FaultProfile::sample_bimodal(rng);
    let hostile_pct = Percent::sample_bimodal(rng);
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
    let chaos_opts = PlanRunOptions {
        seed,
        capacity: chaos_cap,
        profile,
        hostile_pct,
        clean: false,
        task_outputs: 1,
        max_ticks: MAX_PLAN_TICKS,
    };
    let ref_opts = PlanRunOptions {
        seed,
        capacity: ref_cap,
        profile: FaultProfile::clean(),
        hostile_pct: Percent::ZERO,
        clean: true,
        task_outputs: 1,
        max_ticks: MAX_PLAN_TICKS,
    };
    let runs = if seed.is_multiple_of(2) {
        execute_compiled_plan(compiled, &CapabilityPriorityRanker, &chaos_opts).and_then(|c| {
            execute_compiled_plan(compiled, &CausalFifoRanker, &ref_opts).map(|r| (c, r))
        })
    } else {
        execute_compiled_plan(compiled, &CausalFifoRanker, &chaos_opts).and_then(|c| {
            execute_compiled_plan(compiled, &CapabilityPriorityRanker, &ref_opts).map(|r| (c, r))
        })
    };
    runs.and_then(|(chaos_run, ref_run)| {
        ensure_oracle(
            chaos_run.final_context_items == ref_run.final_context_items,
            "plan_differential_capacity_context",
        )
        .map(|()| PlanChaosReport {
            seed: SimSeed(seed),
            filter,
            total_tasks: parsed.len(),
            compiled_tasks: compiled.task_order().len(),
            has_plan_fork: compiled.has_plan_fork(),
            has_plan_join: compiled.has_plan_join(),
            transitive_edges: count_transitive_edges(compiled),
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
    })
}

#[cfg(test)]
#[path = "../tests/unit/plan_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/plan_chaos.rs"]
mod proptests;
