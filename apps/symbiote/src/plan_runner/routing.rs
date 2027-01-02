//! Plan task routing, pinned worktree spawner, and working-directory resolution.

use core::fmt::Write as _;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{View, int, nat};

use symbiote_adapter_cli::{
    AnswerRule, CapabilityTaskRouter, CliExecutionMode, CliTaskRoute, CliTimeoutSecs, CommandSpec,
    MAX_PROMPT_BYTES, ProcessError, ProcessSpawner, PromptText, ResponseSchemaProfile,
    SyntheticOutcome, TaskRoute, TaskRouteKey, WorkingDir, render_routed_job_prompt_for_profile,
};
use symbiote_atlas::PatternId;
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID, ScopeInstanceId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_plan::{BoundTask, CompiledPlan, TaskBinding, TaskBindingBody, TaskId};
use symbiote_runtime::DispatchedJob;
use symbiote_scheduler::Capacity;

use crate::cli::{ExecutionMode, PlanPath};
use crate::session::AppError;

use super::gate_worker::{GateRouteTable, GateTaskRoute};
use super::gates::ResolvedGatePolicy;
use super::types::{CompiledStepList, CompiledStepSummary};

pub(super) fn validated_working_dir(
    field: &'static str,
    raw: &str,
) -> Result<WorkingDir, AppError> {
    let dir = WorkingDir::try_new(raw.to_owned())
        .map_err(|err| AppError::InvalidConfig { field, detail: err.to_string() })?;
    if dir.as_str() != raw {
        return Err(AppError::InvalidConfig {
            field,
            detail: format!(
                "canonical directory path `{raw}` cannot start or end with ASCII whitespace"
            ),
        });
    }
    Ok(dir)
}

pub(super) fn shortest_pinned_limit(
    timeout: Option<CliTimeoutSecs>,
    ceiling: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> Option<(CliTimeoutSecs, u64)> {
    let effective_timeout = match (timeout, ceiling) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let effective_budget_ms = match (effective_timeout.map(CliTimeoutSecs::as_millis), budget_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    effective_budget_ms.map(|ms| (effective_timeout.unwrap_or(CliTimeoutSecs::DEFAULT), ms))
}

pub(super) struct PinnedWorktreeSpawner<S, Clk> {
    pub(super) inner: S,
    clock: Clk,
}

impl<S, Clk> PinnedWorktreeSpawner<S, Clk> {
    pub(super) const fn new(inner: S, clock: Clk) -> Self {
        Self { inner, clock }
    }
}

pub(super) fn verify_pinned_working_dir_with(
    spec: &CommandSpec,
    canonicalize_fn: &mut dyn FnMut(&Path) -> std::io::Result<std::path::PathBuf>,
) -> Result<(), ProcessError> {
    if let Some(dir) = spec.working_dir.as_ref() {
        let expected = Path::new(dir.as_str());
        if !expected.is_dir() {
            return Err(ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: format!(
                    "pinned working directory `{}` no longer exists or is not a directory",
                    expected.display()
                ),
            });
        }
        let actual = canonicalize_fn(expected).map_err(|err| ProcessError::SpawnFailed {
            program: spec.program.as_str().to_owned(),
            detail: format!(
                "failed to re-canonicalize pinned working directory `{}` at dispatch: {err}",
                expected.display()
            ),
        })?;
        if actual != expected {
            return Err(ProcessError::SpawnFailed {
                program: spec.program.as_str().to_owned(),
                detail: format!(
                    "pinned working directory `{}` drifted to `{}` before dispatch",
                    expected.display(),
                    actual.display()
                ),
            });
        }
    }
    Ok(())
}

pub(super) fn verify_pinned_working_dir(spec: &CommandSpec) -> Result<(), ProcessError> {
    verify_pinned_working_dir_with(spec, &mut |p| fs::canonicalize(p))
}

fn verify_and_deduct_budget_dyn(
    clock: &dyn symbiote_runtime::ClockPort,
    ceiling_fn: &mut dyn FnMut() -> Option<CliTimeoutSecs>,
    spec: &CommandSpec,
    timeout: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> Result<Option<(CliTimeoutSecs, u64)>, ProcessError> {
    if budget_ms == Some(0) {
        let limit_secs = shortest_pinned_limit(timeout, ceiling_fn(), Some(0))
            .map_or(CliTimeoutSecs::DEFAULT, |(secs, _)| secs);
        return Err(ProcessError::TimedOut { timeout: limit_secs });
    }
    let started_at = clock.now();
    let limit = shortest_pinned_limit(timeout, ceiling_fn(), budget_ms);
    verify_pinned_working_dir(spec)?;
    match limit {
        Some((limit_secs, limit_ms)) => {
            let elapsed_ms = clock.now().saturating_duration_since(started_at);
            let remaining_ms = limit_ms.saturating_sub(elapsed_ms);
            if remaining_ms == 0 {
                return Err(ProcessError::TimedOut { timeout: limit_secs });
            }
            Ok(Some((limit_secs, remaining_ms)))
        }
        None => Ok(None),
    }
}

fn verify_and_deduct_required_budget_dyn(
    clock: &dyn symbiote_runtime::ClockPort,
    ceiling_fn: &mut dyn FnMut() -> Option<CliTimeoutSecs>,
    spec: &CommandSpec,
    timeout: CliTimeoutSecs,
    budget_ms: Option<u64>,
) -> Result<(CliTimeoutSecs, u64), ProcessError> {
    if budget_ms == Some(0) {
        let limit_secs = ceiling_fn().map_or(timeout, |cap| timeout.min(cap));
        return Err(ProcessError::TimedOut { timeout: limit_secs });
    }
    let started_at = clock.now();
    let limit_secs = ceiling_fn().map_or(timeout, |cap| timeout.min(cap));
    let limit_ms = budget_ms.map_or(limit_secs.as_millis(), |ms| limit_secs.as_millis().min(ms));
    verify_pinned_working_dir(spec)?;
    let elapsed_ms = clock.now().saturating_duration_since(started_at);
    let remaining_ms = limit_ms.saturating_sub(elapsed_ms);
    if remaining_ms == 0 {
        return Err(ProcessError::TimedOut { timeout: limit_secs });
    }
    Ok((limit_secs, remaining_ms))
}

impl<S: ProcessSpawner, Clk: symbiote_runtime::ClockPort> PinnedWorktreeSpawner<S, Clk> {
    fn verify_and_deduct_budget(
        &self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Option<(CliTimeoutSecs, u64)>, ProcessError> {
        verify_and_deduct_budget_dyn(
            &self.clock,
            &mut || self.inner.max_timeout(),
            spec,
            timeout,
            budget_ms,
        )
    }

    fn verify_and_deduct_required_budget(
        &self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: Option<u64>,
    ) -> Result<(CliTimeoutSecs, u64), ProcessError> {
        verify_and_deduct_required_budget_dyn(
            &self.clock,
            &mut || self.inner.max_timeout(),
            spec,
            timeout,
            budget_ms,
        )
    }
}

impl<S: ProcessSpawner, Clk: symbiote_runtime::ClockPort> ProcessSpawner
    for PinnedWorktreeSpawner<S, Clk>
{
    type Handle = S::Handle;

    fn max_timeout(&self) -> Option<CliTimeoutSecs> {
        self.inner.max_timeout()
    }

    fn spawn(&mut self, spec: &CommandSpec) -> Result<Self::Handle, ProcessError> {
        self.verify_and_deduct_budget(spec, None, None).and_then(|budget| match budget {
            Some((limit, remaining_ms)) => self.inner.spawn_with_budget(spec, limit, remaining_ms),
            None => self.inner.spawn(spec),
        })
    }

    fn spawn_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<Self::Handle, ProcessError> {
        self.verify_and_deduct_required_budget(spec, timeout, None).and_then(
            |(limit, remaining_ms)| self.inner.spawn_with_budget(spec, limit, remaining_ms),
        )
    }

    fn spawn_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<Self::Handle, ProcessError> {
        self.verify_and_deduct_required_budget(spec, timeout, Some(budget_ms)).and_then(
            |(limit, remaining_ms)| self.inner.spawn_with_budget(spec, limit, remaining_ms),
        )
    }

    fn spawn_with_stop_handle(
        &mut self,
        spec: &CommandSpec,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
        self.verify_and_deduct_budget(spec, timeout, budget_ms)
            .map_err(symbiote_adapter_cli::ProcessFailure::from_error)
            .and_then(|budget| {
                let (limit, remaining_ms) = budget.unzip();
                self.inner.spawn_with_stop_handle(spec, limit, remaining_ms)
            })
    }

    fn spawn_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &symbiote_adapter_cli::ChildEnvPolicy,
        timeout: Option<CliTimeoutSecs>,
        budget_ms: Option<u64>,
    ) -> Result<Self::Handle, symbiote_adapter_cli::ProcessFailure> {
        self.verify_and_deduct_budget(spec, timeout, budget_ms)
            .map_err(symbiote_adapter_cli::ProcessFailure::from_error)
            .and_then(|budget| {
                let (limit, remaining_ms) = budget.unzip();
                self.inner.spawn_with_env_policy(spec, env_policy, limit, remaining_ms)
            })
    }
}

pub(super) fn path_to_utf8_str<'a>(
    field: &'static str,
    label: &'static str,
    path: &'a Path,
) -> Result<&'a str, AppError> {
    path.to_str().ok_or_else(|| AppError::InvalidConfig {
        field,
        detail: format!("{label} is not valid UTF-8"),
    })
}

pub(super) fn fallback_plan_working_dir_with(
    plan_path: &PlanPath,
    mode: ExecutionMode,
    canonicalize_fn: &mut dyn FnMut(&Path) -> std::io::Result<std::path::PathBuf>,
    absolute_fn: &mut dyn FnMut(&Path) -> std::io::Result<std::path::PathBuf>,
) -> Result<WorkingDir, AppError> {
    let parent = Path::new(plan_path.as_str())
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let resolved = match canonicalize_fn(parent) {
        Ok(canonical) => canonical,
        Err(err) if mode == ExecutionMode::DryRun => {
            absolute_fn(parent).map_err(|abs_err| AppError::InvalidConfig {
                field: "plan_path",
                detail: format!(
                    "failed to resolve plan parent directory `{}`: {abs_err} ({err})",
                    parent.display()
                ),
            })?
        }
        Err(err) => {
            return Err(AppError::InvalidConfig {
                field: "plan_path",
                detail: format!(
                    "failed to canonicalize plan parent directory `{}`: {err}",
                    parent.display()
                ),
            });
        }
    };
    path_to_utf8_str("plan_path", "plan parent directory", &resolved)
        .and_then(|raw| validated_working_dir("plan_path", raw))
}

pub(super) fn fallback_plan_working_dir(
    plan_path: &PlanPath,
    mode: ExecutionMode,
) -> Result<WorkingDir, AppError> {
    fallback_plan_working_dir_with(plan_path, mode, &mut |p| fs::canonicalize(p), &mut |p| {
        std::path::absolute(p)
    })
}

pub(super) fn resolve_task_working_dir_with(
    task: &BoundTask,
    fallback_dir: &WorkingDir,
    mode: ExecutionMode,
    canonicalize_fn: &mut dyn FnMut(&Path) -> std::io::Result<std::path::PathBuf>,
) -> Result<WorkingDir, AppError> {
    let Some(worktree) = task.git_worktree_path() else {
        return Ok(fallback_dir.clone());
    };
    let raw_path = Path::new(worktree.as_str());
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        Path::new(fallback_dir.as_str()).join(raw_path)
    };
    let resolved_path = if mode == ExecutionMode::Execute {
        if !joined.is_dir() {
            let task_label = task.task_id().as_str();
            return Err(AppError::InvalidConfig {
                field: "git_worktree_path",
                detail: format!(
                    "task `{task_label}` worktree directory `{}` does not exist",
                    joined.display()
                ),
            });
        }
        canonicalize_fn(&joined).map_err(|err| AppError::InvalidConfig {
            field: "git_worktree_path",
            detail: format!(
                "failed to canonicalize worktree directory `{}`: {err}",
                joined.display()
            ),
        })?
    } else if let Ok(canonical) = canonicalize_fn(&joined) {
        canonical
    } else {
        std::path::absolute(&joined).unwrap_or(joined)
    };
    path_to_utf8_str("git_worktree_path", "task worktree directory", &resolved_path)
        .and_then(|raw| validated_working_dir("git_worktree_path", raw))
}

pub(super) fn resolve_task_working_dir(
    task: &BoundTask,
    fallback_dir: &WorkingDir,
    mode: ExecutionMode,
) -> Result<WorkingDir, AppError> {
    resolve_task_working_dir_with(task, fallback_dir, mode, &mut |p| fs::canonicalize(p))
}

pub(super) fn checked_prompt_text(text: String) -> Result<PromptText, AppError> {
    PromptText::try_new(text)
        .map_err(|err| AppError::InvalidConfig { field: "instructions", detail: err.to_string() })
}

pub(super) fn render_task_instructions(task: &BoundTask) -> Result<PromptText, AppError> {
    let task_id = task.task_id().as_str();
    let title = task.title().as_str();
    let mut text = String::new();
    let _ = writeln!(text, "Execute Symbiote plan task `{task_id}`.");
    let _ = writeln!(text, "Title: {title}");
    if let Some(description) = task.description() {
        match PromptText::quote_control_text(description.as_str()) {
            Some(quoted) => {
                let _ = writeln!(text, "Description (quoted): {quoted}");
            }
            None => {
                let _ = writeln!(text, "Description: {}", description.as_str());
            }
        }
    }
    if task.depends_on().is_empty() {
        let _ = writeln!(text, "Depends on: none");
    } else {
        let deps: Vec<&str> = task.depends_on().iter().map(TaskId::as_str).collect();
        let _ = writeln!(text, "Depends on: {}", deps.join(", "));
    }
    if let Some(branch) = task.git_branch() {
        let _ = writeln!(text, "Git branch: {}", branch.as_str());
    }
    if let Some(attempt) = task.attempt() {
        let try_num = attempt.try_number().as_u8();
        let max_tries = attempt.max_tries().as_u8();
        if attempt.is_first_try() {
            let _ = writeln!(
                text,
                "Attempt: {try_num} of {max_tries}. Reporting outcome 1 routes to external verification gates."
            );
        } else {
            let _ = writeln!(
                text,
                "Attempt: {try_num} of {max_tries}. Previous external verification gates failed. Inspect the working directory and continue from where the previous worker stopped. Use the gate failure feedback in the job context to fix the underlying issue. Report outcome 1 when ready for re-verification or outcome 2 if you cannot complete the task."
            );
        }
    }
    let _ = write!(
        text,
        "Complete this bounded task in the configured working directory and return ONLY the structured JSON response (`outcome`, `context_delta`, and optional `expansion`) conforming to the schema."
    );
    checked_prompt_text(text)
}

/// Build the same route on first submission and after a provider failure.
pub(super) fn task_route(instructions: PromptText, working_dir: WorkingDir) -> TaskRoute {
    TaskRoute::Cli(
        CliTaskRoute::new(Some(instructions), Some(working_dir))
            .with_answer_rule(AnswerRule::DoneOrNotDone),
    )
}

pub(super) fn insert_plan_route(
    router: &mut CapabilityTaskRouter,
    route_key: TaskRouteKey,
    route: TaskRoute,
) -> Result<(), AppError> {
    drop(router.insert(route_key, route).map_err(|err| AppError::InvalidConfig {
        field: "task_router",
        detail: err.to_string(),
    })?);
    Ok(())
}

pub(super) fn build_plan_router_with_base(
    plan_path: &PlanPath,
    compiled: &CompiledPlan,
    mode: ExecutionMode,
) -> Result<(CapabilityTaskRouter, CompiledStepList, WorkingDir), AppError> {
    let (router, _gate_routes, steps, base_dir, _policy) =
        build_plan_router_with_gates(plan_path, compiled, mode, None)?;
    Ok((router, steps, base_dir))
}

verin::verus! {
    /// Recursive ASCII decimal digit width for any positive integer `n >= 1`.
    spec fn spec_decimal_width(n: int) -> nat
        decreases n,
    {
        if n < 10 {
            1
        } else {
            1 + spec_decimal_width(n / 10)
        }
    }

    /// Formal proof that decimal digit width is monotonically non-decreasing on positive integers.
    proof fn lemma_decimal_width_monotonic(a: int, b: int)
        requires
            1 <= a,
            a <= b,
        ensures
            spec_decimal_width(a) <= spec_decimal_width(b),
        decreases b,
    {
        if b >= 10 && a >= 10 {
            lemma_decimal_width_monotonic(a / 10, b / 10);
        }
    }

    /// Formal proof that every valid [`JobId`] satisfies `1 <= job_id@ <= MAX_JOB_ID`
    /// via [`JobId`]'s `#[verifier::type_invariant]` and therefore has decimal digit
    /// width at most [`JobId::MAX`]'s decimal width.
    proof fn lemma_preflight_job_id_bounds_all_job_ids(tracked job_id: &JobId)
        ensures
            1 <= job_id@ && job_id@ <= symbiote_kernel::MAX_JOB_ID as int,
            spec_decimal_width(job_id@)
                <= spec_decimal_width(symbiote_kernel::MAX_JOB_ID as int),
    {
        job_id.lemma_domain_bounds();
        lemma_decimal_width_monotonic(job_id@, symbiote_kernel::MAX_JOB_ID as int);
    }

    /// Return the worst-case [`JobId`] ([`JobId::MAX`]) used during preflight prompt
    /// rendering, proving its decimal width upper-bounds every valid [`JobId`] value.
    fn preflight_worst_case_job_id() -> (out: JobId)
        ensures
            out@ == symbiote_kernel::MAX_JOB_ID as int,
            forall|raw: u64| 1 <= raw && raw <= symbiote_kernel::MAX_JOB_ID ==>
                #[trigger] spec_decimal_width(raw as int) <= spec_decimal_width(out@),
    {
        let out = JobId::const_new::<{ symbiote_kernel::MAX_JOB_ID }>();
        proof {
            assert forall|raw: u64| 1 <= raw && raw <= symbiote_kernel::MAX_JOB_ID implies
                #[trigger] spec_decimal_width(raw as int) <= spec_decimal_width(out@)
            by {
                lemma_decimal_width_monotonic(raw as int, out@);
            }
        }
        out
    }
}

const _: () = assert!(
    symbiote_kernel::MAX_JOB_ID == JobId::MAX.as_u64(),
    "preflight worst-case JobId ceiling must match JobId::MAX"
);

pub(super) struct PromptPreflight<'a> {
    pub(super) initial_context: &'a Context<String>,
    pub(super) catalog_ids: &'a [PatternId],
    pub(super) profile: ResponseSchemaProfile,
    pub(super) max_prompt_bytes: usize,
}

fn preflight_routed_task_prompt(
    transition: TransitionId,
    capability: CapabilityId,
    instructions: &PromptText,
    preflight: &PromptPreflight<'_>,
) -> Result<(), AppError> {
    let preflight_job = DispatchedJob {
        job_id: preflight_worst_case_job_id(),
        scope: ROOT_SCOPE_ID,
        transition,
        input: EffectiveInput::new(capability, preflight.initial_context.clone()),
        deadline_epoch_ms: None,
    };
    let mut rendered = render_routed_job_prompt_for_profile(
        &preflight_job,
        preflight.catalog_ids,
        Some(instructions),
        preflight.profile,
    );
    AnswerRule::DoneOrNotDone.append_to(&mut rendered);
    let prompt = checked_prompt_text(rendered)?;
    let actual = prompt.as_str().len();
    if actual > preflight.max_prompt_bytes {
        return Err(AppError::InvalidConfig {
            field: "instructions",
            detail: format!(
                "rendered task prompt length {actual} bytes exceeds provider limit {} bytes",
                preflight.max_prompt_bytes
            ),
        });
    }
    Ok(())
}

fn route_task_binding(
    binding: &TaskBinding,
    task: &BoundTask,
    routing: &PlanRouting,
    preflight: &PromptPreflight<'_>,
) -> (Result<Option<TaskRoute>, AppError>, CompiledStepSummary) {
    let working_dir =
        routing.workdirs_by_task.get(task.task_id()).unwrap_or(&routing.fallback_dir).clone();
    let route_res = render_task_instructions(task).and_then(|instructions| {
        preflight_routed_task_prompt(
            binding.transition_id(),
            binding.capability_id(),
            &instructions,
            preflight,
        )
        .map(|()| task_route(instructions, working_dir.clone()))
    });
    (
        route_res.map(Some),
        CompiledStepSummary::Task {
            transition_id: binding.transition_id(),
            task: task.clone(),
            working_dir,
        },
    )
}

fn route_plan_binding(
    binding: &TaskBinding,
    routing: &PlanRouting,
    trial: Option<&super::gates::GateCommandSpec>,
    preflight: &PromptPreflight<'_>,
    router: &mut CapabilityTaskRouter,
    gate_routes: &mut GateRouteTable,
) -> Result<CompiledStepSummary, AppError> {
    let PlanRouting { workdirs_by_task, fallback_dir, policy: gate_policy } = routing;
    let route_key = TaskRouteKey::root(binding.transition_id(), binding.capability_id());
    let (maybe_route, step) = match binding.body() {
        TaskBindingBody::PlanFork => (
            Ok(Some(TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())))),
            CompiledStepSummary::PlanFork { transition_id: binding.transition_id() },
        ),
        TaskBindingBody::PlanJoin(leaves) => (
            Ok(Some(TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())))),
            CompiledStepSummary::PlanJoin {
                transition_id: binding.transition_id(),
                leaves: leaves.clone(),
            },
        ),
        TaskBindingBody::Task(task) => route_task_binding(binding, task, routing, preflight),
        TaskBindingBody::GateTrial(id) => {
            let command = trial.ok_or_else(|| AppError::InvalidConfig {
                field: "gate_loop",
                detail: format!("missing marked command for task `{}`", id.as_str()),
            })?;
            let working_dir = workdirs_by_task.get(id).unwrap_or(fallback_dir).clone();
            drop(gate_routes.insert(
                route_key,
                GateTaskRoute {
                    task_id: id.clone(),
                    attempt: None,
                    working_dir: working_dir.clone(),
                    commands: vec![command.clone()],
                },
            ));
            (
                Ok(None),
                CompiledStepSummary::GateTrial {
                    transition_id: binding.transition_id(),
                    capability_id: binding.capability_id(),
                    task_id: id.clone(),
                    working_dir,
                    command: command.display_command(),
                },
            )
        }
        TaskBindingBody::Gate(gate) => {
            let Some(policy) = gate_policy else {
                return Err(AppError::InvalidConfig {
                    field: "gate_loop",
                    detail: "gate-loop routing requires configured external gate policy".to_owned(),
                });
            };
            let working_dir = workdirs_by_task.get(gate.task_id()).unwrap_or(fallback_dir).clone();
            let commands = policy.commands_for_task(gate.task_id()).to_vec();
            drop(gate_routes.insert(
                route_key,
                GateTaskRoute {
                    task_id: gate.task_id().clone(),
                    attempt: Some(gate.attempt()),
                    working_dir: working_dir.clone(),
                    commands,
                },
            ));
            (
                Ok(None),
                CompiledStepSummary::Gate {
                    transition_id: binding.transition_id(),
                    gate: gate.clone(),
                    working_dir,
                },
            )
        }
        TaskBindingBody::GatePass(gate_pass) => (
            Ok(Some(TaskRoute::Synthetic(SyntheticOutcome::empty(GuardTag::const_new::<1>())))),
            CompiledStepSummary::GatePass {
                transition_id: binding.transition_id(),
                gate_pass: gate_pass.clone(),
            },
        ),
    };
    maybe_route
        .and_then(|opt| match opt {
            Some(route) => insert_plan_route(router, route_key, route),
            None => Ok(()),
        })
        .map(|()| step)
}

pub(super) fn build_plan_router_with_gates(
    plan_path: &PlanPath,
    compiled: &CompiledPlan,
    mode: ExecutionMode,
    gate_config: Option<&super::gates::GateCliConfig>,
) -> Result<
    (
        CapabilityTaskRouter,
        GateRouteTable,
        CompiledStepList,
        WorkingDir,
        Option<ResolvedGatePolicy>,
    ),
    AppError,
> {
    let empty_context = Context::empty();
    let preflight = PromptPreflight {
        initial_context: &empty_context,
        catalog_ids: &[],
        profile: ResponseSchemaProfile::Standard,
        max_prompt_bytes: MAX_PROMPT_BYTES,
    };
    let routing = PlanRouting::resolve(plan_path, compiled, mode, gate_config)?;
    let (router, gate_routes, steps) = routing.bind(compiled, &preflight)?;
    Ok((router, gate_routes, steps, routing.fallback_dir, routing.policy))
}

/// Resolve the immutable policy once, against the exact directories used for dispatch.
pub(super) struct PlanRouting {
    pub(super) fallback_dir: WorkingDir,
    pub(super) policy: Option<ResolvedGatePolicy>,
    workdirs_by_task: BTreeMap<TaskId, WorkingDir>,
}

impl PlanRouting {
    pub(super) fn resolve(
        plan_path: &PlanPath,
        compiled: &CompiledPlan,
        mode: ExecutionMode,
        gate_config: Option<&super::gates::GateCliConfig>,
    ) -> Result<Self, AppError> {
        let fallback_dir = fallback_plan_working_dir(plan_path, mode)?;
        let mut workdirs_by_task: BTreeMap<TaskId, WorkingDir> = BTreeMap::new();
        let mut protected_dirs = vec![fallback_dir.clone()];

        for binding in compiled.bindings().values() {
            if let TaskBindingBody::Task(task) = binding.body()
                && !workdirs_by_task.contains_key(task.task_id())
            {
                let working_dir = resolve_task_working_dir(task, &fallback_dir, mode)?;
                if !protected_dirs.contains(&working_dir) {
                    protected_dirs.push(working_dir.clone());
                }
                drop(workdirs_by_task.insert(task.task_id().clone(), working_dir));
            }
        }

        let policy = gate_config
            .map(|cfg| ResolvedGatePolicy::resolve(cfg, compiled.task_order(), &protected_dirs))
            .transpose()?;

        Ok(Self { fallback_dir, policy, workdirs_by_task })
    }

    pub(super) fn bind(
        &self,
        compiled: &CompiledPlan,
        preflight: &PromptPreflight<'_>,
    ) -> Result<(CapabilityTaskRouter, GateRouteTable, CompiledStepList), AppError> {
        let mut router = CapabilityTaskRouter::new();
        let mut gate_routes = GateRouteTable::new();
        let mut steps = Vec::with_capacity(compiled.bindings().len());
        // Consume marked commands in transition order, including repeated commands.
        let mut bindings: Vec<_> = compiled.bindings().values().collect();
        bindings.sort_by_key(|binding| binding.transition_id());
        let mut trials = BTreeMap::new();
        for binding in bindings {
            let trial = if let TaskBindingBody::GateTrial(id) = binding.body() {
                self.policy.as_ref().and_then(|policy| {
                    trials.entry(id).or_insert_with(|| policy.trials_for_task(id)).next()
                })
            } else {
                None
            };
            steps.push(route_plan_binding(
                binding,
                self,
                trial,
                preflight,
                &mut router,
                &mut gate_routes,
            )?);
        }
        Ok((router, gate_routes, CompiledStepList::from_proven_bounded(steps)))
    }
}

/// Build a [`CapabilityTaskRouter`] and bounded [`CompiledStepList`] from `compiled`.
///
/// Synthetic `PlanFork` and `PlanJoin` transitions bind directly to an empty
/// [`SyntheticOutcome`] with `GuardTag(1)` so structural synchronization runs
/// instantaneously without spawning subprocesses. Real `PlanTask` transitions
/// bind to [`CliTaskRoute`] carrying task instructions and a canonicalized
/// [`WorkingDir`].
///
/// # Errors
///
/// Returns [`AppError`] if any task instructions, working directory, or route
/// capacity check fails validation.
pub fn build_plan_router(
    plan_path: &PlanPath,
    compiled: &CompiledPlan,
    mode: ExecutionMode,
) -> Result<(CapabilityTaskRouter, CompiledStepList), AppError> {
    let (router, steps, _base_dir) = build_plan_router_with_base(plan_path, compiled, mode)?;
    Ok((router, steps))
}

/// Look up the root-scope [`TaskBinding`] in `compiled` for a `Job` at
/// `(scope, transition)` with an optional `CapabilityId` guard.
///
/// Returns `None` for any child `ScopeInstance` (`scope != ROOT_SCOPE_ID`),
/// any spliced `TransitionId` absent from the compiled root `WorkflowNet`,
/// or any `CapabilityId` mismatch.
#[must_use]
pub fn compiled_binding_for_job(
    compiled: &CompiledPlan,
    scope: ScopeInstanceId,
    transition: TransitionId,
    capability: Option<CapabilityId>,
) -> Option<&TaskBinding> {
    if scope != ROOT_SCOPE_ID {
        return None;
    }
    compiled
        .binding_for_transition(transition)
        .filter(|binding| capability.is_none_or(|cap| binding.capability_id() == cap))
}

verin::verus! {
    /// Return `true` when `worker_mode` is writable (non-`ReadOnly`) and
    /// scheduler `capacity` exceeds `1`, requiring exclusive working-directory
    /// ownership across concurrently runnable tasks.
    #[inline]
    #[must_use]
    pub(super) const fn requires_exclusive_write_workdir(
        worker_mode: CliExecutionMode,
        capacity: Capacity,
    ) -> (out: bool)
        ensures
            out <==> (!matches!(worker_mode, CliExecutionMode::ReadOnly) && capacity@ > 1),
    {
        !matches!(worker_mode, CliExecutionMode::ReadOnly) && capacity.as_u16() > 1
    }
}

fn collect_task_ancestors(
    idx: usize,
    tasks: &[(&BoundTask, &WorkingDir)],
    index_by_id: &BTreeMap<&str, usize>,
    visit_state: &mut [u8],
    ancestors: &mut [Vec<u64>],
) {
    if visit_state[idx] != 0 {
        return;
    }
    visit_state[idx] = 1;
    let words = ancestors[idx].len();
    let mut bits = vec![0u64; words];
    for &dep_idx in tasks[idx].0.depends_on().iter().filter_map(|dep| index_by_id.get(dep.as_str()))
    {
        collect_task_ancestors(dep_idx, tasks, index_by_id, visit_state, ancestors);
        bits[dep_idx / 64] |= 1u64 << (dep_idx % 64);
        for (dst, &src) in bits.iter_mut().zip(ancestors[dep_idx].iter()) {
            *dst |= src;
        }
    }
    ancestors[idx] = bits;
    visit_state[idx] = 2;
}

fn has_ancestor(ancestors: &[Vec<u64>], ancestor: usize, descendant: usize) -> bool {
    (ancestors[descendant][ancestor / 64] & (1u64 << (ancestor % 64))) != 0
}

/// Validate that concurrently runnable writable tasks do not share a resolved
/// [`WorkingDir`].
///
/// When `worker_mode` is writable (non-`ReadOnly`) and `capacity > 1`, every
/// pair of compiled tasks sharing a resolved working directory must be ordered
/// by a transitive dependency path in the compiled task DAG. `ReadOnly` mode,
/// `capacity == 1`, dependency-ordered tasks sharing a directory, and
/// concurrent tasks assigned distinct worktrees are always admitted.
///
/// # Errors
///
/// Returns [`AppError::InvalidConfig`] (`field: "working_dir"`) naming the
/// colliding tasks and shared working directory when two concurrent writable
/// tasks share a resolved directory.
pub fn validate_concurrent_write_workdirs(
    steps: &[CompiledStepSummary],
    worker_mode: CliExecutionMode,
    capacity: Capacity,
) -> Result<(), AppError> {
    if !requires_exclusive_write_workdir(worker_mode, capacity) {
        return Ok(());
    }
    let mut tasks: Vec<(&BoundTask, &WorkingDir)> = Vec::new();
    let mut seen_tasks: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut by_dir: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for step in steps {
        if let CompiledStepSummary::Task { task, working_dir, .. } = step
            && seen_tasks.insert(task.task_id().as_str())
        {
            let idx = tasks.len();
            tasks.push((task, working_dir));
            by_dir.entry(working_dir.as_str()).or_default().push(idx);
        }
    }
    if by_dir.values().all(|group| group.len() < 2) {
        return Ok(());
    }
    let index_by_id: BTreeMap<&str, usize> =
        tasks.iter().enumerate().map(|(idx, (task, _))| (task.task_id().as_str(), idx)).collect();
    let words = tasks.len().div_ceil(64);
    let mut visit_state = vec![0u8; tasks.len()];
    let mut ancestors = vec![vec![0u64; words]; tasks.len()];
    for idx in 0..tasks.len() {
        collect_task_ancestors(idx, &tasks, &index_by_id, &mut visit_state, &mut ancestors);
    }
    for (dir, group) in by_dir {
        if group.len() < 2 {
            continue;
        }
        for (pos, &first) in group.iter().enumerate() {
            for &second in &group[pos + 1..] {
                if !has_ancestor(&ancestors, first, second)
                    && !has_ancestor(&ancestors, second, first)
                {
                    return Err(AppError::InvalidConfig {
                        field: "working_dir",
                        detail: format!(
                            "concurrent writable tasks `{}` and `{}` share resolved working directory `{dir}` under worker_mode `{}` and capacity {}; assign distinct `git_worktree_path` directories, order them with `depends_on`, or run with `--capacity 1` or `--worker-mode read-only`",
                            tasks[first].0.task_id().as_str(),
                            tasks[second].0.task_id().as_str(),
                            worker_mode.as_str(),
                            capacity.into_inner(),
                        ),
                    });
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/plan_runner_routing.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/plan_runner_routing.rs"]
mod proptests;
