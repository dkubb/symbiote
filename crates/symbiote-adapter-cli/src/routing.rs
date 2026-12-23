//! Scoped `(ScopeInstanceId, TransitionId, CapabilityId)` execution routing for local CLI workers.
//!
//! Enables `symbiote` sessions to route each compiled atomic `Transition` at a
//! specific `(ScopeInstanceId, TransitionId, CapabilityId)` to custom task
//! instructions and an isolated per-task [`WorkingDir`] (such as a 1:1 Git
//! worktree), or to resolve structural fork/join `Transition`s directly via a
//! deterministic [`SyntheticOutcome`] without spawning a subprocess.

use core::fmt;
use core::fmt::Write as _;
use std::collections::BTreeMap;

use symbiote_atlas::PatternId;
use symbiote_context::Context;
use symbiote_kernel::{CapabilityId, ROOT_SCOPE_ID, ScopeInstanceId};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_provider_contract::{
    PromptText, ResponseSchemaProfile, render_job_prompt_for_profile,
};
use symbiote_runtime::DispatchedJob;

use crate::answer_rule::AnswerRule;
use crate::runner::WorkingDir;

/// Maximum number of scoped task routes permitted in [`CapabilityTaskRouter`].
pub const MAX_TASK_ROUTES: usize = 1024;

/// Scoped `(ScopeInstanceId, TransitionId, CapabilityId)` key for [`CapabilityTaskRouter`].
///
/// Requires exact scope, transition, and capability matches so spliced child
/// `ScopeInstance` `Job`s or fresh root-spliced `Transition`s cannot hijack
/// compiled root `PlanFork`/`PlanJoin` synthetic outcomes or another task's
/// isolated [`WorkingDir`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskRouteKey {
    scope: ScopeInstanceId,
    transition: TransitionId,
    capability: CapabilityId,
}

impl TaskRouteKey {
    /// Construct a [`TaskRouteKey`] matching one exact `(scope, transition, capability)` triple.
    #[inline]
    #[must_use]
    pub const fn new(
        scope: ScopeInstanceId,
        transition: TransitionId,
        capability: CapabilityId,
    ) -> Self {
        Self { scope, transition, capability }
    }

    /// Construct a root-scoped [`TaskRouteKey`] (`ROOT_SCOPE_ID`, `transition`, `capability`).
    #[inline]
    #[must_use]
    pub const fn root(transition: TransitionId, capability: CapabilityId) -> Self {
        Self::new(ROOT_SCOPE_ID, transition, capability)
    }

    /// Derive the exact [`TaskRouteKey`] for a dispatched [`DispatchedJob`].
    #[inline]
    #[must_use]
    pub const fn for_job<Item>(job: &DispatchedJob<Item>) -> Self {
        Self::new(job.scope, job.transition, *job.input.capability())
    }

    /// Return the bound [`ScopeInstanceId`].
    #[inline]
    #[must_use]
    pub const fn scope(&self) -> ScopeInstanceId {
        self.scope
    }

    /// Return the bound [`TransitionId`].
    #[inline]
    #[must_use]
    pub const fn transition(&self) -> TransitionId {
        self.transition
    }

    /// Return the bound [`CapabilityId`].
    #[inline]
    #[must_use]
    pub const fn capability(&self) -> CapabilityId {
        self.capability
    }
}

/// Typed error returned when constructing or updating [`CapabilityTaskRouter`]
/// exceeds [`MAX_TASK_ROUTES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRouteError {
    actual: usize,
    max: usize,
}

impl fmt::Display for TaskRouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "capability task route count {} exceeds maximum {}", self.actual, self.max)
    }
}

impl core::error::Error for TaskRouteError {}

/// Validated scoped CLI invocation route.
///
/// Overrides the default rendered instructions and/or [`WorkingDir`] from
/// [`crate::CliProviderConfig`] for one [`TaskRouteKey`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliTaskRoute {
    instructions: Option<PromptText>,
    working_dir: Option<WorkingDir>,
    answer_rule: AnswerRule,
}

impl CliTaskRoute {
    /// Construct a [`CliTaskRoute`] with optional custom instructions and [`WorkingDir`].
    #[inline]
    #[must_use]
    pub const fn new(instructions: Option<PromptText>, working_dir: Option<WorkingDir>) -> Self {
        Self { instructions, working_dir, answer_rule: AnswerRule::AnyOutcome }
    }

    /// Construct a [`CliTaskRoute`] supplying custom validated task instructions.
    #[inline]
    #[must_use]
    pub const fn with_instructions(instructions: PromptText) -> Self {
        Self::new(Some(instructions), None)
    }

    /// Construct a [`CliTaskRoute`] overriding only the child process [`WorkingDir`].
    #[inline]
    #[must_use]
    pub const fn with_working_dir(working_dir: WorkingDir) -> Self {
        Self::new(None, Some(working_dir))
    }

    /// Attach or replace the per-task [`WorkingDir`] override.
    #[inline]
    #[must_use]
    pub fn with_working_dir_override(mut self, working_dir: WorkingDir) -> Self {
        self.working_dir = Some(working_dir);
        self
    }

    /// Configure the [`AnswerRule`] enforced on the provider response and appended to the prompt.
    #[inline]
    #[must_use]
    pub const fn with_answer_rule(mut self, answer_rule: AnswerRule) -> Self {
        self.answer_rule = answer_rule;
        self
    }

    /// Return the configured [`AnswerRule`] for this route.
    #[inline]
    #[must_use]
    pub const fn answer_rule(&self) -> AnswerRule {
        self.answer_rule
    }

    /// Return the optional custom task instructions for this capability.
    #[inline]
    #[must_use]
    pub const fn instructions(&self) -> Option<&PromptText> {
        self.instructions.as_ref()
    }

    /// Return the optional [`WorkingDir`] override for this capability.
    #[inline]
    #[must_use]
    pub const fn working_dir(&self) -> Option<&WorkingDir> {
        self.working_dir.as_ref()
    }
}

/// Deterministic instant completion outcome for a structural `Transition` that
/// requires no external CLI subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntheticOutcome {
    outcome: GuardTag,
    context_delta: Context<String>,
}

impl SyntheticOutcome {
    /// Construct a [`SyntheticOutcome`] with validated `outcome` and bounded `context_delta`.
    #[inline]
    #[must_use]
    pub const fn new(outcome: GuardTag, context_delta: Context<String>) -> Self {
        Self { outcome, context_delta }
    }

    /// Construct a [`SyntheticOutcome`] emitting `outcome` with an empty `Context` delta.
    #[inline]
    #[must_use]
    pub fn empty(outcome: GuardTag) -> Self {
        Self { outcome, context_delta: Context::empty() }
    }

    /// Return the emitted [`GuardTag`] outcome.
    #[inline]
    #[must_use]
    pub const fn outcome(&self) -> GuardTag {
        self.outcome
    }

    /// Borrow the bounded `Context` delta appended to the derived `Context`.
    #[inline]
    #[must_use]
    pub const fn context_delta(&self) -> &Context<String> {
        &self.context_delta
    }
}

/// Closed scoped execution route separating CLI subprocess
/// invocations from instant synthetic completions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskRoute {
    /// Execute the `Job` through the configured local CLI provider with route overrides.
    Cli(CliTaskRoute),
    /// Resolve the `Job` immediately with a deterministic [`SyntheticOutcome`].
    Synthetic(SyntheticOutcome),
}

/// Closed policy controlling how CLI workers handle dispatched `Job`s lacking
/// an explicit [`TaskRoute`] in [`CapabilityTaskRouter`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum UnroutedJobPolicy {
    /// Fall back to [`crate::CliProviderConfig`] defaults when no route matches.
    #[verin(wire = "allow-fallback")]
    AllowFallback,
    /// Reject any unrouted `Job` fail-closed without spawning a subprocess.
    #[verin(wire = "fail-closed")]
    FailClosed,
}

impl Default for UnroutedJobPolicy {
    #[inline]
    fn default() -> Self {
        Self::AllowFallback
    }
}

/// Bounded deterministic map from [`TaskRouteKey`] to [`TaskRoute`] (`0..=1024`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityTaskRouter {
    routes: BTreeMap<TaskRouteKey, TaskRoute>,
    unrouted_policy: UnroutedJobPolicy,
}

impl CapabilityTaskRouter {
    /// Construct an empty [`CapabilityTaskRouter`] with [`UnroutedJobPolicy::AllowFallback`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { routes: BTreeMap::new(), unrouted_policy: UnroutedJobPolicy::AllowFallback }
    }

    /// Validate `routes.len() <= MAX_TASK_ROUTES` and construct a [`CapabilityTaskRouter`].
    ///
    /// # Errors
    ///
    /// Returns [`TaskRouteError`] if `routes.len() > MAX_TASK_ROUTES`.
    pub fn try_from_map(routes: BTreeMap<TaskRouteKey, TaskRoute>) -> Result<Self, TaskRouteError> {
        if routes.len() > MAX_TASK_ROUTES {
            return Err(TaskRouteError { actual: routes.len(), max: MAX_TASK_ROUTES });
        }
        Ok(Self { routes, unrouted_policy: UnroutedJobPolicy::AllowFallback })
    }

    /// Override the [`UnroutedJobPolicy`] applied when a dispatched `Job` matches no route.
    #[inline]
    #[must_use]
    pub const fn with_unrouted_policy(mut self, unrouted_policy: UnroutedJobPolicy) -> Self {
        self.unrouted_policy = unrouted_policy;
        self
    }

    /// Return the configured [`UnroutedJobPolicy`].
    #[inline]
    #[must_use]
    pub const fn unrouted_policy(&self) -> UnroutedJobPolicy {
        self.unrouted_policy
    }

    /// Insert or replace the [`TaskRoute`] for `key`.
    ///
    /// Replacing an existing `key` route succeeds even when the router
    /// already holds [`MAX_TASK_ROUTES`] entries.
    ///
    /// # Errors
    ///
    /// Returns [`TaskRouteError`] if inserting a new key would exceed [`MAX_TASK_ROUTES`].
    pub fn insert(
        &mut self,
        key: TaskRouteKey,
        route: TaskRoute,
    ) -> Result<Option<TaskRoute>, TaskRouteError> {
        if !self.routes.contains_key(&key) && self.routes.len() >= MAX_TASK_ROUTES {
            return Err(TaskRouteError { actual: self.routes.len() + 1, max: MAX_TASK_ROUTES });
        }
        Ok(self.routes.insert(key, route))
    }

    /// Look up the configured [`TaskRoute`] for `key`, if any.
    #[inline]
    #[must_use]
    pub fn get(&self, key: TaskRouteKey) -> Option<&TaskRoute> {
        self.routes.get(&key)
    }

    /// Look up the configured [`TaskRoute`] matching `job`'s exact
    /// `(scope, transition, capability)` key, if any.
    #[inline]
    #[must_use]
    pub fn get_for_job<Item>(&self, job: &DispatchedJob<Item>) -> Option<&TaskRoute> {
        self.get(TaskRouteKey::for_job(job))
    }

    /// Return the number of configured scoped routes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.routes.len()
    }

    /// Return `true` when zero scoped routes are configured.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }
}

/// Render a deterministic structured instruction payload for `job` embedding
/// the JSON Schema selected by `profile`, optionally prefixing capability-specific
/// `instructions` ahead of the standard `Job` `Context`, `PatternId` catalog,
/// and JSON Schema contract.
#[must_use]
pub fn render_routed_job_prompt_for_profile(
    job: &DispatchedJob<String>,
    catalog_ids: &[PatternId],
    instructions: Option<&PromptText>,
    profile: ResponseSchemaProfile,
) -> String {
    let base = render_job_prompt_for_profile(job, catalog_ids, profile);
    let Some(custom) = instructions else {
        return base;
    };
    let mut out = String::with_capacity(custom.as_str().len() + base.len() + 24);
    let _ = writeln!(out, "Task instructions:\n{}\n", custom.as_str());
    out.push_str(&base);
    out
}

/// Render a deterministic structured instruction payload for `job`, optionally
/// prefixing capability-specific `instructions` ahead of the standard `Job`
/// `Context`, `PatternId` catalog, and JSON Schema contract.
#[must_use]
pub fn render_routed_job_prompt(
    job: &DispatchedJob<String>,
    catalog_ids: &[PatternId],
    instructions: Option<&PromptText>,
) -> String {
    render_routed_job_prompt_for_profile(
        job,
        catalog_ids,
        instructions,
        ResponseSchemaProfile::Standard,
    )
}

#[cfg(test)]
#[path = "../tests/unit/routing.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/routing.rs"]
mod proptests;
