//! Deterministic per-capability [`RoutingPolicy`] and Verus-verified [`WorkflowCostSummary`] accounting.

use alloc::vec::Vec;
use core::fmt;

use symbiote_petri::{TransitionBody, WorkflowNet};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, nat, seq};

#[cfg(verus_keep_ghost)]
use crate::action::NativeTransition;
use crate::action::{
    CapabilityClass, MAX_TOKEN_BUDGET, ModelName, NativeOperation, ProviderFamily, TokenBudget,
    WorkflowAction,
};

/// Maximum static per-transition LLM token budget sum representable in
/// [`WorkflowCostSummary`] (`65_535 * 2_000_000 = 131_070_000_000`).
pub const MAX_WORKFLOW_TOKEN_BUDGET: u64 = 131_070_000_000;

const _: () = assert!(MAX_WORKFLOW_TOKEN_BUDGET == (u16::MAX as u64) * (MAX_TOKEN_BUDGET as u64));

/// Validated LLM model route pairing a [`ProviderFamily`], bounded [`ModelName`],
/// and strictly positive [`TokenBudget`].
#[verin::model]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelRoute {
    /// Provider family serving the target model.
    provider: ProviderFamily,
    /// Validated model identifier within the provider family.
    model: ModelName,
    /// Strictly positive upper bound on LLM tokens for one execution.
    token_budget: TokenBudget,
}

/// Total deterministic mapping from every [`CapabilityClass`] variant to a
/// validated [`ModelRoute`].
///
/// Because every capability owns a dedicated field, missing a route for any
/// [`CapabilityClass`] is structurally unrepresentable.
#[verin::model]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoutingPolicy {
    /// Route for [`CapabilityClass::Plan`] transitions.
    plan: ModelRoute,
    /// Route for [`CapabilityClass::Implement`] transitions.
    implement: ModelRoute,
    /// Route for [`CapabilityClass::Review`] transitions.
    review: ModelRoute,
    /// Route for [`CapabilityClass::Fixup`] transitions.
    fixup: ModelRoute,
    /// Route for [`CapabilityClass::Summarize`] transitions.
    summarize: ModelRoute,
}

/// Verified static accounting summary of `NativeTransition`, `LlmTransition`,
/// total declared atomic `Transition` counts, and static per-transition LLM
/// token budget sum across a `WorkflowNet`.
///
/// Each declared atomic `Transition` is counted once, so `max_llm_token_budget`
/// is a static per-transition budget sum and not a dynamic whole-execution
/// upper bound for cyclic feedback loops.
///
/// Cross-field invariants enforce:
/// - `native_transitions + llm_transitions == total_transitions`
/// - `max_llm_token_budget == 0` if and only if `llm_transitions == 0`
/// - `llm_transitions <= max_llm_token_budget <= llm_transitions * MAX_TOKEN_BUDGET`
#[verin::model(no_proptest, no_schemars)]
#[verin::check(
    TransitionCountMismatch,
    "native_transitions plus llm_transitions must equal total_transitions",
    exec = Self::check_count_sum,
    spec = Self::spec_count_sum
)]
#[verin::check(
    TokenBudgetMismatch,
    "max_llm_token_budget must match llm_transitions zero and per-transition token bounds",
    exec = Self::check_budget_bounds,
    spec = Self::spec_budget_bounds
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkflowCostSummary {
    /// Count of zero-token `NativeTransition` payloads (`0..=65_535`).
    #[verin(0..=65535)]
    native_transitions: u16,
    /// Count of capability-routed `LlmTransition` payloads (`0..=65_535`).
    #[verin(0..=65535)]
    llm_transitions: u16,
    /// Total declared atomic `Transition` count (`0..=65_535`).
    #[verin(0..=65535)]
    total_transitions: u16,
    /// Static per-transition LLM token budget sum across declared `LlmTransition` payloads.
    #[verin(0..=131_070_000_000)]
    max_llm_token_budget: u64,
}

/// Rejection returned when summarizing a `WorkflowNet` exceeds [`WorkflowCostSummary`] capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CostSummaryError {
    /// Total atomic `Transition` count across nested scopes exceeded `u16::MAX` (`65_535`).
    TransitionCountOverflow,
}

impl fmt::Display for CostSummaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TransitionCountOverflow => f.write_str(
                "workflow atomic transition count exceeds WorkflowCostSummary u16 limit",
            ),
        }
    }
}

impl core::error::Error for CostSummaryError {}

verin::verus! {
    /// Deterministic execution target produced by resolving a [`WorkflowAction`]
    /// against a [`RoutingPolicy`].
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum ActionExecutionPlan {
        /// Zero-token deterministic mechanical execution requiring no LLM call.
        Native {
            /// Deterministic zero-token operation to execute.
            operation: NativeOperation,
        },
        /// Capability-routed LLM execution bound to a validated [`ModelRoute`].
        Llm {
            /// Capability class requested by the `Transition`.
            capability: CapabilityClass,
            /// Resolved [`ModelRoute`] carrying provider, model, and positive token budget.
            route: ModelRoute,
        },
    }

    impl ModelRoute {
        /// Clone this [`ModelRoute`] preserving exact field equality for Verus callers.
        #[inline]
        #[must_use]
        fn clone_verified(&self) -> (out: Self)
            ensures
                out.spec_provider() == self.spec_provider(),
                out.spec_model()@ == self.spec_model()@,
                out.spec_token_budget() == self.spec_token_budget(),
        {
            Self::new(*self.provider(), self.model().clone(), *self.token_budget())
        }
    }

    impl ActionExecutionPlan {
        /// Specification upper bound on LLM tokens consumed by this execution plan.
        pub open spec fn spec_token_cost_bound(&self) -> u32 {
            match *self {
                Self::Native { .. } => 0u32,
                Self::Llm { route, .. } => route.spec_token_budget()@ as u32,
            }
        }

        /// Return the upper bound on LLM tokens consumed by this execution plan.
        ///
        /// Always returns `0` for [`ActionExecutionPlan::Native`] and the positive
        /// [`TokenBudget`] (`1..=2_000_000`) for [`ActionExecutionPlan::Llm`].
        #[inline]
        #[must_use]
        pub fn token_cost_bound(&self) -> (out: u32)
            ensures
                out == self.spec_token_cost_bound(),
                match *self {
                    Self::Native { .. } => out == 0u32,
                    Self::Llm { .. } => 1u32 <= out && out <= 2_000_000u32,
                },
        {
            match self {
                Self::Native { .. } => 0,
                Self::Llm { route, .. } => route.token_budget().as_u32(),
            }
        }
    }

    impl RoutingPolicy {
        /// Specification total dispatch from [`CapabilityClass`] to its configured [`ModelRoute`].
        pub open spec fn spec_route_for(&self, capability: CapabilityClass) -> ModelRoute {
            match capability {
                CapabilityClass::Plan => self.spec_plan(),
                CapabilityClass::Implement => self.spec_implement(),
                CapabilityClass::Review => self.spec_review(),
                CapabilityClass::Fixup => self.spec_fixup(),
                CapabilityClass::Summarize => self.spec_summarize(),
            }
        }

        /// Specification LLM token budget contributed by one [`WorkflowAction`].
        ///
        /// Every [`WorkflowAction::Native`] contributes `0`; every
        /// [`WorkflowAction::Llm`] contributes its resolved route's positive
        /// [`TokenBudget`].
        pub open spec fn spec_action_budget(&self, action: WorkflowAction) -> int {
            match action {
                WorkflowAction::Native(_) => 0int,
                WorkflowAction::Llm(tr) => {
                    self.spec_route_for(tr.spec_capability()).spec_token_budget()@ as int
                }
            }
        }

        /// Resolve `capability` deterministically to its configured [`ModelRoute`].
        ///
        /// Total over every [`CapabilityClass`] variant by construction.
        #[inline]
        #[must_use]
        pub fn route_for(&self, capability: CapabilityClass) -> (out: &ModelRoute)
            ensures
                *out == self.spec_route_for(capability),
                1 <= out.spec_token_budget()@ && out.spec_token_budget()@ <= 2_000_000,
        {
            let route = match capability {
                CapabilityClass::Plan => self.plan(),
                CapabilityClass::Implement => self.implement(),
                CapabilityClass::Review => self.review(),
                CapabilityClass::Fixup => self.fixup(),
                CapabilityClass::Summarize => self.summarize(),
            };
            let _ = route.token_budget().as_u32();
            route
        }

        /// Specification static LLM token budget for a projected [`ActionCostKind`].
        spec fn spec_kind_budget(self, kind: ActionCostKind) -> int {
            match kind {
                ActionCostKind::Native => 0int,
                ActionCostKind::Llm(capability) => {
                    self.spec_route_for(capability).spec_token_budget()@
                }
            }
        }

        /// Resolve a [`WorkflowAction`] into a deterministic [`ActionExecutionPlan`].
        ///
        /// Native actions resolve to [`ActionExecutionPlan::Native`] with zero
        /// LLM token cost; LLM actions resolve to [`ActionExecutionPlan::Llm`]
        /// with the exact [`ModelRoute`] from [`Self::route_for`].
        #[inline]
        #[must_use]
        pub fn resolve_action(&self, action: &WorkflowAction) -> (out: ActionExecutionPlan)
            ensures
                match *action {
                    WorkflowAction::Native(tr) => {
                        out matches ActionExecutionPlan::Native { operation }
                            && operation == tr.spec_operation()
                            && out.spec_token_cost_bound() == 0u32
                    }
                    WorkflowAction::Llm(tr) => {
                        out matches ActionExecutionPlan::Llm { capability, route }
                            && capability == tr.spec_capability()
                            && route.spec_provider()
                                == self.spec_route_for(tr.spec_capability()).spec_provider()
                            && route.spec_model()@
                                == self.spec_route_for(tr.spec_capability()).spec_model()@
                            && route.spec_token_budget()
                                == self.spec_route_for(tr.spec_capability()).spec_token_budget()
                            && 1u32 <= out.spec_token_cost_bound()
                            && out.spec_token_cost_bound() as int
                                == self.spec_action_budget(*action)
                    }
                },
        {
            match action {
                WorkflowAction::Native(tr) => {
                    ActionExecutionPlan::Native { operation: *tr.operation() }
                }
                WorkflowAction::Llm(tr) => {
                    let capability = *tr.capability();
                    let route = self.route_for(capability).clone_verified();
                    ActionExecutionPlan::Llm { capability, route }
                }
            }
        }
    }

    /// Recursive specification count of [`WorkflowAction::Native`] items in `actions`.
    pub open spec fn spec_native_count(actions: Seq<WorkflowAction>) -> nat
        decreases actions.len(),
    {
        if actions.len() == 0 {
            0nat
        } else {
            let prefix = actions.drop_last();
            let last = actions.last();
            spec_native_count(prefix) + if last is Native { 1nat } else { 0nat }
        }
    }

    /// Recursive specification count of [`WorkflowAction::Llm`] items in `actions`.
    pub open spec fn spec_llm_count(actions: Seq<WorkflowAction>) -> nat
        decreases actions.len(),
    {
        if actions.len() == 0 {
            0nat
        } else {
            let prefix = actions.drop_last();
            let last = actions.last();
            spec_llm_count(prefix) + if last is Llm { 1nat } else { 0nat }
        }
    }

    /// Recursive specification sum of LLM token budgets across `actions` under `policy`.
    pub open spec fn spec_actions_budget(
        policy: RoutingPolicy,
        actions: Seq<WorkflowAction>,
    ) -> int
        decreases actions.len(),
    {
        if actions.len() == 0 {
            0int
        } else {
            spec_actions_budget(policy, actions.drop_last())
                + policy.spec_action_budget(actions.last())
        }
    }

    /// Prove that pure native action sequences always incur zero LLM token budget.
    pub proof fn lemma_pure_native_actions_have_zero_budget(
        policy: RoutingPolicy,
        actions: Seq<WorkflowAction>,
    )
        requires
            forall|i: int| 0 <= i < actions.len() ==> (#[trigger] actions[i]) is Native,
        ensures
            spec_llm_count(actions) == 0nat,
            spec_native_count(actions) == actions.len(),
            spec_actions_budget(policy, actions) == 0int,
        decreases actions.len(),
    {
        if actions.len() > 0 {
            let prefix = actions.drop_last();
            assert forall|i: int| 0 <= i < prefix.len() implies (#[trigger] prefix[i]) is Native by {
                assert(prefix[i] == actions[i]);
            }
            lemma_pure_native_actions_have_zero_budget(policy, prefix);
            assert(actions.last() == actions[actions.len() - 1]);
        }
    }

    /// Prove that converting any `WorkflowAction` at `idx` to a [`NativeTransition`]
    /// preserves or strictly reduces `spec_actions_budget`.
    ///
    /// When `actions[idx]` is [`WorkflowAction::Llm`], the resulting budget is
    /// strictly lower by its positive resolved [`TokenBudget`].
    pub proof fn lemma_converting_llm_to_native_reduces_budget(
        policy: RoutingPolicy,
        actions: Seq<WorkflowAction>,
        idx: int,
        replacement: NativeTransition,
    )
        requires
            0 <= idx < actions.len(),
            1 <= policy.spec_plan().spec_token_budget()@,
            1 <= policy.spec_implement().spec_token_budget()@,
            1 <= policy.spec_review().spec_token_budget()@,
            1 <= policy.spec_fixup().spec_token_budget()@,
            1 <= policy.spec_summarize().spec_token_budget()@,
        ensures
            ({
                let updated = actions.update(idx, WorkflowAction::Native(replacement));
                spec_actions_budget(policy, updated) + policy.spec_action_budget(actions[idx])
                    == spec_actions_budget(policy, actions)
                    && spec_actions_budget(policy, updated)
                        <= spec_actions_budget(policy, actions)
                    && (actions[idx] is Llm ==> spec_actions_budget(policy, updated)
                        < spec_actions_budget(policy, actions))
            }),
        decreases actions.len(),
    {
        let updated = actions.update(idx, WorkflowAction::Native(replacement));
        let last_idx = actions.len() - 1;
        if idx == last_idx {
            assert(updated.drop_last() =~= actions.drop_last());
            assert(updated.last() == WorkflowAction::Native(replacement));
            assert(actions.last() == actions[idx]);
        } else {
            assert(updated.drop_last() =~= actions.drop_last().update(
                idx,
                WorkflowAction::Native(replacement),
            ));
            assert(updated.last() == actions.last());
            assert(actions.drop_last()[idx] == actions[idx]);
            lemma_converting_llm_to_native_reduces_budget(
                policy,
                actions.drop_last(),
                idx,
                replacement,
            );
        }
    }

    /// Prove that removing any `WorkflowAction` at `idx` preserves or strictly
    /// reduces `spec_actions_budget`.
    pub proof fn lemma_removing_action_preserves_or_reduces_budget(
        policy: RoutingPolicy,
        actions: Seq<WorkflowAction>,
        idx: int,
    )
        requires
            0 <= idx < actions.len(),
            1 <= policy.spec_plan().spec_token_budget()@,
            1 <= policy.spec_implement().spec_token_budget()@,
            1 <= policy.spec_review().spec_token_budget()@,
            1 <= policy.spec_fixup().spec_token_budget()@,
            1 <= policy.spec_summarize().spec_token_budget()@,
        ensures
            ({
                let removed = actions.remove(idx);
                spec_actions_budget(policy, removed) + policy.spec_action_budget(actions[idx])
                    == spec_actions_budget(policy, actions)
                    && spec_actions_budget(policy, removed)
                        <= spec_actions_budget(policy, actions)
                    && (actions[idx] is Llm ==> spec_actions_budget(policy, removed)
                        < spec_actions_budget(policy, actions))
            }),
        decreases actions.len(),
    {
        let removed = actions.remove(idx);
        let last_idx = actions.len() - 1;
        if idx == last_idx {
            assert(removed =~= actions.drop_last());
            assert(actions.last() == actions[idx]);
        } else {
            assert(removed.drop_last() =~= actions.drop_last().remove(idx));
            assert(removed.last() == actions.last());
            assert(actions.drop_last()[idx] == actions[idx]);
            lemma_removing_action_preserves_or_reduces_budget(policy, actions.drop_last(), idx);
        }
    }

    impl WorkflowCostSummary {
        /// Specification predicate enforcing `native + llm == total`.
        pub open spec fn spec_count_sum(
            native_transitions: u16,
            llm_transitions: u16,
            total_transitions: u16,
            _max_llm_token_budget: u64,
        ) -> bool {
            (native_transitions as int) + (llm_transitions as int) == (total_transitions as int)
        }

        /// Executable predicate matching [`Self::spec_count_sum`].
        #[inline]
        fn check_count_sum(
            native_transitions: &u16,
            llm_transitions: &u16,
            total_transitions: &u16,
            _max_llm_token_budget: &u64,
        ) -> (out: bool)
            ensures
                out == Self::spec_count_sum(
                    *native_transitions,
                    *llm_transitions,
                    *total_transitions,
                    *_max_llm_token_budget,
                ),
        {
            u32::from(*native_transitions) + u32::from(*llm_transitions)
                == u32::from(*total_transitions)
        }

        /// Specification predicate enforcing exact zero and per-transition LLM budget bounds.
        pub open spec fn spec_budget_bounds(
            _native_transitions: u16,
            llm_transitions: u16,
            _total_transitions: u16,
            max_llm_token_budget: u64,
        ) -> bool {
            if llm_transitions == 0 {
                max_llm_token_budget == 0
            } else {
                (max_llm_token_budget as int) >= (llm_transitions as int)
                    && (max_llm_token_budget as int) <= (llm_transitions as int) * 2_000_000int
            }
        }

        /// Executable predicate matching [`Self::spec_budget_bounds`].
        #[inline]
        fn check_budget_bounds(
            _native_transitions: &u16,
            llm_transitions: &u16,
            _total_transitions: &u16,
            max_llm_token_budget: &u64,
        ) -> (out: bool)
            ensures
                out == Self::spec_budget_bounds(
                    *_native_transitions,
                    *llm_transitions,
                    *_total_transitions,
                    *max_llm_token_budget,
                ),
        {
            let llm = u64::from(*llm_transitions);
            if llm == 0 {
                *max_llm_token_budget == 0
            } else {
                *max_llm_token_budget >= llm && *max_llm_token_budget <= llm * 2_000_000u64
            }
        }

        /// Construct an empty zero-transition [`WorkflowCostSummary`].
        #[inline]
        #[must_use]
        #[expect(
            clippy::unwrap_used,
            reason = "Verus statically proves WorkflowCostSummary::try_new(0, 0, 0, 0) is Ok"
        )]
        pub fn zero() -> (out: Self)
            ensures
                out.spec_native_transitions() == 0u16,
                out.spec_llm_transitions() == 0u16,
                out.spec_total_transitions() == 0u16,
                out.spec_max_llm_token_budget() == 0u64,
        {
            Self::try_new(0, 0, 0, 0).unwrap()
        }

        /// Record one projected [`ActionCostKind`] resolved under `policy`,
        /// returning `None` if `total_transitions` is already at `u16::MAX`.
        #[inline]
        #[must_use]
        fn record_cost_kind(
            self,
            policy: &RoutingPolicy,
            kind: &ActionCostKind,
        ) -> (out: Option<Self>)
            ensures
                match out {
                    None => self.spec_total_transitions() == u16::MAX,
                    Some(next) => {
                        self.spec_total_transitions() < u16::MAX
                            && next.spec_total_transitions()
                                == self.spec_total_transitions() + 1
                            && next.spec_native_transitions() as int
                                + next.spec_llm_transitions() as int
                                == next.spec_total_transitions() as int
                            && next.spec_max_llm_token_budget() as int
                                == self.spec_max_llm_token_budget() as int
                                    + policy.spec_kind_budget(*kind)
                            && match *kind {
                                ActionCostKind::Native => {
                                    next.spec_native_transitions()
                                        == self.spec_native_transitions() + 1
                                        && next.spec_llm_transitions()
                                            == self.spec_llm_transitions()
                                        && next.spec_max_llm_token_budget()
                                            == self.spec_max_llm_token_budget()
                                }
                                ActionCostKind::Llm(_) => {
                                    next.spec_native_transitions()
                                        == self.spec_native_transitions()
                                        && next.spec_llm_transitions()
                                            == self.spec_llm_transitions() + 1
                                }
                            }
                    }
                },
        {
            let total = *self.total_transitions();
            if total == u16::MAX {
                return None;
            }
            let native = *self.native_transitions();
            let llm = *self.llm_transitions();
            let budget = *self.max_llm_token_budget();
            let (next_native, next_llm, next_budget) = match kind {
                ActionCostKind::Native => (native + 1, llm, budget),
                ActionCostKind::Llm(capability) => {
                    let route = policy.route_for(*capability);
                    let step_budget = u64::from(route.token_budget().as_u32());
                    (native, llm + 1, budget + step_budget)
                }
            };
            Self::try_new(next_native, next_llm, total + 1, next_budget).ok()
        }

        /// Record one [`WorkflowAction`] resolved under `policy`, returning `None`
        /// if `total_transitions` is already at `u16::MAX`.
        ///
        /// Verus proves that every [`WorkflowAction::Native`] adds `0` to
        /// `max_llm_token_budget` and every [`WorkflowAction::Llm`] adds its
        /// exact resolved [`TokenBudget`].
        #[inline]
        #[must_use]
        pub fn record_action(
            self,
            policy: &RoutingPolicy,
            action: &WorkflowAction,
        ) -> (out: Option<Self>)
            ensures
                match out {
                    None => self.spec_total_transitions() == u16::MAX,
                    Some(next) => {
                        self.spec_total_transitions() < u16::MAX
                            && next.spec_total_transitions()
                                == self.spec_total_transitions() + 1
                            && next.spec_native_transitions() as int
                                + next.spec_llm_transitions() as int
                                == next.spec_total_transitions() as int
                            && next.spec_max_llm_token_budget() as int
                                == self.spec_max_llm_token_budget() as int
                                    + policy.spec_action_budget(*action)
                            && match *action {
                                WorkflowAction::Native(_) => {
                                    next.spec_native_transitions()
                                        == self.spec_native_transitions() + 1
                                        && next.spec_llm_transitions()
                                            == self.spec_llm_transitions()
                                        && next.spec_max_llm_token_budget()
                                            == self.spec_max_llm_token_budget()
                                }
                                WorkflowAction::Llm(_) => {
                                    next.spec_native_transitions()
                                        == self.spec_native_transitions()
                                        && next.spec_llm_transitions()
                                            == self.spec_llm_transitions() + 1
                                }
                            }
                    }
                },
        {
            let kind = ActionCostKind::from_action(action);
            self.record_cost_kind(policy, &kind)
        }

        /// Combine two [`WorkflowCostSummary`] values, returning `None` if their
        /// combined `total_transitions` exceeds `u16::MAX`.
        #[inline]
        #[must_use]
        pub fn merge(self, other: Self) -> (out: Option<Self>)
            ensures
                match out {
                    None => {
                        (self.spec_total_transitions() as int)
                            + (other.spec_total_transitions() as int)
                            > (u16::MAX as int)
                    }
                    Some(sum) => {
                        sum.spec_native_transitions() as int
                            == self.spec_native_transitions() as int
                                + other.spec_native_transitions() as int
                            && sum.spec_llm_transitions() as int
                                == self.spec_llm_transitions() as int
                                    + other.spec_llm_transitions() as int
                            && sum.spec_total_transitions() as int
                                == self.spec_total_transitions() as int
                                    + other.spec_total_transitions() as int
                            && sum.spec_max_llm_token_budget() as int
                                == self.spec_max_llm_token_budget() as int
                                    + other.spec_max_llm_token_budget() as int
                    }
                },
        {
            let total_sum =
                u32::from(*self.total_transitions()) + u32::from(*other.total_transitions());
            if total_sum > u32::from(u16::MAX) {
                return None;
            }
            let native_sum = *self.native_transitions() + *other.native_transitions();
            let llm_sum = *self.llm_transitions() + *other.llm_transitions();
            let total_u16 = *self.total_transitions() + *other.total_transitions();
            let budget_sum = *self.max_llm_token_budget() + *other.max_llm_token_budget();
            Self::try_new(native_sum, llm_sum, total_u16, budget_sum).ok()
        }

        /// Summarize a slice of [`WorkflowAction`] values deterministically under `policy`.
        ///
        /// Returns `None` if `actions.len() > u16::MAX`.
        #[must_use]
        pub fn summarize_actions(
            policy: &RoutingPolicy,
            actions: &[WorkflowAction],
        ) -> (out: Option<Self>)
            ensures
                match out {
                    None => actions@.len() > u16::MAX as int,
                    Some(summary) => {
                        actions@.len() <= u16::MAX as int
                            && summary.spec_native_transitions() as nat
                                == spec_native_count(actions@)
                            && summary.spec_llm_transitions() as nat == spec_llm_count(actions@)
                            && summary.spec_total_transitions() as int == actions@.len()
                            && summary.spec_max_llm_token_budget() as int
                                == spec_actions_budget(*policy, actions@)
                            && (summary.spec_llm_transitions() == 0
                                ==> summary.spec_max_llm_token_budget() == 0)
                    }
                },
        {
            if actions.len() > usize::from(u16::MAX) {
                return None;
            }
            let mut native: u16 = 0;
            let mut llm: u16 = 0;
            let mut total: u16 = 0;
            let mut budget: u64 = 0;
            let mut idx: usize = 0;
            while idx < actions.len()
                invariant
                    idx <= actions.len(),
                    actions.len() <= u16::MAX as usize,
                    native as nat == spec_native_count(actions@.subrange(0, idx as int)),
                    llm as nat == spec_llm_count(actions@.subrange(0, idx as int)),
                    total as int == idx as int,
                    (native as int) + (llm as int) == (total as int),
                    budget as int == spec_actions_budget(*policy, actions@.subrange(0, idx as int)),
                    Self::spec_budget_bounds(native, llm, total, budget),
                decreases actions.len() - idx,
            {
                proof {
                    let prefix = actions@.subrange(0, idx as int);
                    let next_prefix = actions@.subrange(0, (idx + 1) as int);
                    assert(next_prefix.drop_last() =~= prefix);
                    assert(next_prefix.last() == actions@[idx as int]);
                }
                match &actions[idx] {
                    WorkflowAction::Native(_) => {
                        native += 1;
                    }
                    WorkflowAction::Llm(tr) => {
                        let route = policy.route_for(*tr.capability());
                        let step_budget = u64::from(route.token_budget().as_u32());
                        llm += 1;
                        budget += step_budget;
                    }
                }
                total += 1;
                idx += 1;
            }
            proof {
                assert(actions@.subrange(0, actions.len() as int) =~= actions@);
            }
            Self::try_new(native, llm, total, budget).ok()
        }
    }

    /// Minimal cost-accounting projection of a [`WorkflowAction`], avoiding owned
    /// `StepLabel` clones during workflow traversal.
    enum ActionCostKind {
        Native,
        Llm(CapabilityClass),
    }

    impl ActionCostKind {
        /// Specification projection of a [`WorkflowAction`] to its cost kind.
        spec fn spec_from_action(action: WorkflowAction) -> Self {
            match action {
                WorkflowAction::Native(_) => Self::Native,
                WorkflowAction::Llm(tr) => Self::Llm(tr.spec_capability()),
            }
        }

        /// Project a [`WorkflowAction`] without cloning its `StepLabel`.
        #[inline]
        fn from_action(action: &WorkflowAction) -> (out: Self)
            ensures
                out == Self::spec_from_action(*action),
        {
            match action {
                WorkflowAction::Native(_) => Self::Native,
                WorkflowAction::Llm(tr) => Self::Llm(*tr.capability()),
            }
        }
    }

    /// Recursive specification count of [`ActionCostKind::Native`] items in `kinds`.
    spec fn spec_kind_native_count(kinds: Seq<ActionCostKind>) -> nat
        decreases kinds.len(),
    {
        if kinds.len() == 0 {
            0nat
        } else {
            spec_kind_native_count(kinds.drop_last())
                + if kinds.last() is Native { 1nat } else { 0nat }
        }
    }

    /// Recursive specification count of [`ActionCostKind::Llm`] items in `kinds`.
    spec fn spec_kind_llm_count(kinds: Seq<ActionCostKind>) -> nat
        decreases kinds.len(),
    {
        if kinds.len() == 0 {
            0nat
        } else {
            spec_kind_llm_count(kinds.drop_last()) + if kinds.last() is Llm { 1nat } else { 0nat }
        }
    }

    /// Recursive specification sum of LLM token budgets across projected `kinds`.
    spec fn spec_kinds_budget(policy: RoutingPolicy, kinds: Seq<ActionCostKind>) -> int
        decreases kinds.len(),
    {
        if kinds.len() == 0 {
            0int
        } else {
            spec_kinds_budget(policy, kinds.drop_last()) + policy.spec_kind_budget(kinds.last())
        }
    }

    /// Specification element-wise projection from `WorkflowAction` to `ActionCostKind`.
    spec fn spec_project_actions(actions: Seq<WorkflowAction>) -> Seq<ActionCostKind> {
        Seq::new(actions.len(), |i: int| ActionCostKind::spec_from_action(actions[i]))
    }

    /// Prove that projecting `WorkflowAction` items to [`ActionCostKind`] preserves
    /// length, native/LLM counts, and exact static LLM token budgets.
    proof fn lemma_project_actions_preserves_accounting(
        policy: RoutingPolicy,
        actions: Seq<WorkflowAction>,
    )
        ensures
            spec_project_actions(actions).len() == actions.len(),
            spec_kind_native_count(spec_project_actions(actions)) == spec_native_count(actions),
            spec_kind_llm_count(spec_project_actions(actions)) == spec_llm_count(actions),
            spec_kinds_budget(policy, spec_project_actions(actions))
                == spec_actions_budget(policy, actions),
        decreases actions.len(),
    {
        let projected = spec_project_actions(actions);
        if actions.len() == 0 {
            assert(projected =~= Seq::empty());
        } else {
            let prefix = actions.drop_last();
            let projected_prefix = spec_project_actions(prefix);
            assert(projected.drop_last() =~= projected_prefix);
            assert(projected.last() == ActionCostKind::spec_from_action(actions.last()));
            lemma_project_actions_preserves_accounting(policy, prefix);
        }
    }

    /// Recursive transition-body tree projected from a `WorkflowNet<WorkflowAction, G>`.
    enum ActionTreeNode {
        Atomic(ActionCostKind),
        Composite(Vec<ActionTreeNode>),
    }

    /// Specification flattening of one [`ActionTreeNode`] into its projected cost kinds.
    spec fn spec_flatten_node(node: ActionTreeNode) -> Seq<ActionCostKind>
        decreases node,
    {
        match node {
            ActionTreeNode::Atomic(kind) => seq![kind],
            ActionTreeNode::Composite(children) => {
                spec_flatten_forest_prefix(children@, children@.len())
            }
        }
    }

    /// Specification flattening of the first `len` items of a forest of [`ActionTreeNode`]s.
    spec fn spec_flatten_forest_prefix(
        nodes: Seq<ActionTreeNode>,
        len: nat,
    ) -> Seq<ActionCostKind>
        decreases nodes, len,
    {
        if len == 0 || len > nodes.len() {
            Seq::empty()
        } else {
            spec_flatten_forest_prefix(nodes, (len - 1) as nat)
                + spec_flatten_node(nodes[len - 1])
        }
    }

    /// Specification flattening of an entire [`ActionTreeNode`] slice into projected cost kinds.
    spec fn spec_flatten_forest(nodes: Seq<ActionTreeNode>) -> Seq<ActionCostKind> {
        spec_flatten_forest_prefix(nodes, nodes.len())
    }

    /// Prove that concatenating two action sequences adds their counts and budgets.
    pub proof fn lemma_concat_counts_and_budget(
        policy: RoutingPolicy,
        left: Seq<WorkflowAction>,
        right: Seq<WorkflowAction>,
    )
        ensures
            spec_native_count(left + right)
                == spec_native_count(left) + spec_native_count(right),
            spec_llm_count(left + right) == spec_llm_count(left) + spec_llm_count(right),
            spec_actions_budget(policy, left + right)
                == spec_actions_budget(policy, left) + spec_actions_budget(policy, right),
        decreases right.len(),
    {
        if right.len() == 0 {
            assert(left + right =~= left);
        } else {
            let right_prefix = right.drop_last();
            assert((left + right).drop_last() =~= left + right_prefix);
            assert((left + right).last() == right.last());
            lemma_concat_counts_and_budget(policy, left, right_prefix);
        }
    }

    /// Prove that concatenating two projected kind sequences adds their counts and budgets.
    proof fn lemma_concat_kind_counts_and_budget(
        policy: RoutingPolicy,
        left: Seq<ActionCostKind>,
        right: Seq<ActionCostKind>,
    )
        ensures
            spec_kind_native_count(left + right)
                == spec_kind_native_count(left) + spec_kind_native_count(right),
            spec_kind_llm_count(left + right)
                == spec_kind_llm_count(left) + spec_kind_llm_count(right),
            spec_kinds_budget(policy, left + right)
                == spec_kinds_budget(policy, left) + spec_kinds_budget(policy, right),
        decreases right.len(),
    {
        if right.len() == 0 {
            assert(left + right =~= left);
        } else {
            let right_prefix = right.drop_last();
            assert((left + right).drop_last() =~= left + right_prefix);
            assert((left + right).last() == right.last());
            lemma_concat_kind_counts_and_budget(policy, left, right_prefix);
        }
    }

    /// Prove that flattened forest prefix length is monotonic in the prefix count.
    proof fn lemma_flatten_prefix_len_monotonic(
        nodes: Seq<ActionTreeNode>,
        start: nat,
        end: nat,
    )
        requires
            start <= end,
            end <= nodes.len(),
        ensures
            spec_flatten_forest_prefix(nodes, start).len()
                <= spec_flatten_forest_prefix(nodes, end).len(),
        decreases end - start,
    {
        if start < end {
            lemma_flatten_prefix_len_monotonic(nodes, start, (end - 1) as nat);
        }
    }

    /// Recursively summarize an [`ActionTreeNode`] slice and prove exact
    /// equivalence to flattened projected-kind accounting.
    fn summarize_action_nodes(
        policy: &RoutingPolicy,
        nodes: &[ActionTreeNode],
    ) -> (out: Option<WorkflowCostSummary>)
        ensures
            match out {
                None => spec_flatten_forest(nodes@).len() > u16::MAX as int,
                Some(summary) => {
                    let flat = spec_flatten_forest(nodes@);
                    flat.len() <= u16::MAX as int
                        && summary.spec_native_transitions() as nat
                            == spec_kind_native_count(flat)
                        && summary.spec_llm_transitions() as nat == spec_kind_llm_count(flat)
                        && summary.spec_total_transitions() as int == flat.len()
                        && summary.spec_max_llm_token_budget() as int
                            == spec_kinds_budget(*policy, flat)
                }
            },
        decreases nodes@,
    {
        let mut summary = WorkflowCostSummary::zero();
        let mut idx: usize = 0;
        while idx < nodes.len()
            invariant
                idx <= nodes.len(),
                ({
                    let flat = spec_flatten_forest_prefix(nodes@, idx as nat);
                    summary.spec_native_transitions() as nat == spec_kind_native_count(flat)
                        && summary.spec_llm_transitions() as nat == spec_kind_llm_count(flat)
                        && summary.spec_total_transitions() as int == flat.len()
                        && summary.spec_max_llm_token_budget() as int
                            == spec_kinds_budget(*policy, flat)
                }),
            decreases nodes.len() - idx,
        {
            match &nodes[idx] {
                ActionTreeNode::Atomic(kind) => {
                    let next = summary.record_cost_kind(policy, kind);
                    match next {
                        Some(updated) => {
                            proof {
                                let prev_flat = spec_flatten_forest_prefix(nodes@, idx as nat);
                                let next_flat =
                                    spec_flatten_forest_prefix(nodes@, (idx + 1) as nat);
                                let step_seq = seq![*kind];
                                assert(nodes@[idx as int] == ActionTreeNode::Atomic(*kind));
                                assert(spec_flatten_node(nodes@[idx as int]) == step_seq);
                                assert(next_flat =~= prev_flat + step_seq);
                                assert(next_flat.drop_last() =~= prev_flat);
                                assert(next_flat.last() == *kind);
                            }
                            summary = updated;
                        }
                        None => {
                            proof {
                                let prev_flat = spec_flatten_forest_prefix(nodes@, idx as nat);
                                let next_flat =
                                    spec_flatten_forest_prefix(nodes@, (idx + 1) as nat);
                                let step_seq = seq![*kind];
                                assert(nodes@[idx as int] == ActionTreeNode::Atomic(*kind));
                                assert(spec_flatten_node(nodes@[idx as int]) == step_seq);
                                assert(next_flat =~= prev_flat + step_seq);
                                lemma_flatten_prefix_len_monotonic(
                                    nodes@,
                                    (idx + 1) as nat,
                                    nodes@.len(),
                                );
                            }
                            return None;
                        }
                    }
                }
                ActionTreeNode::Composite(children) => {
                    proof {
                        assert(nodes@[idx as int] == ActionTreeNode::Composite(*children));
                    }
                    let child_opt = summarize_action_nodes(policy, children.as_slice());
                    match child_opt {
                        Some(child_summary) => {
                            let merged = summary.merge(child_summary);
                            match merged {
                                Some(updated) => {
                                    proof {
                                        let prev_flat =
                                            spec_flatten_forest_prefix(nodes@, idx as nat);
                                        let next_flat =
                                            spec_flatten_forest_prefix(nodes@, (idx + 1) as nat);
                                        let child_flat = spec_flatten_forest(children@);
                                        assert(spec_flatten_node(nodes@[idx as int]) == child_flat);
                                        assert(next_flat =~= prev_flat + child_flat);
                                        lemma_concat_kind_counts_and_budget(
                                            *policy,
                                            prev_flat,
                                            child_flat,
                                        );
                                    }
                                    summary = updated;
                                }
                                None => {
                                    proof {
                                        let prev_flat =
                                            spec_flatten_forest_prefix(nodes@, idx as nat);
                                        let next_flat =
                                            spec_flatten_forest_prefix(nodes@, (idx + 1) as nat);
                                        let child_flat = spec_flatten_forest(children@);
                                        assert(spec_flatten_node(nodes@[idx as int]) == child_flat);
                                        assert(next_flat =~= prev_flat + child_flat);
                                        lemma_flatten_prefix_len_monotonic(
                                            nodes@,
                                            (idx + 1) as nat,
                                            nodes@.len(),
                                        );
                                    }
                                    return None;
                                }
                            }
                        }
                        None => {
                            proof {
                                let prev_flat = spec_flatten_forest_prefix(nodes@, idx as nat);
                                let next_flat =
                                    spec_flatten_forest_prefix(nodes@, (idx + 1) as nat);
                                let child_flat = spec_flatten_forest(children@);
                                assert(spec_flatten_node(nodes@[idx as int]) == child_flat);
                                assert(next_flat =~= prev_flat + child_flat);
                                lemma_flatten_prefix_len_monotonic(
                                    nodes@,
                                    (idx + 1) as nat,
                                    nodes@.len(),
                                );
                            }
                            return None;
                        }
                    }
                }
            }
            idx += 1;
        }
        Some(summary)
    }
}

/// Maximum number of atomic transitions projected before stopping early to
/// witness [`CostSummaryError::TransitionCountOverflow`] (`u16::MAX + 1`).
const MAX_PROJECTED_ATOMIC_NODES: usize = (u16::MAX as usize) + 1;

fn project_action_nodes_bounded<G>(
    workflow: &WorkflowNet<WorkflowAction, G>,
    observed_atomic: &mut usize,
) -> Vec<ActionTreeNode> {
    let mut nodes = Vec::new();
    for transition in workflow.net().transitions() {
        if *observed_atomic >= MAX_PROJECTED_ATOMIC_NODES {
            break;
        }
        match transition.body() {
            TransitionBody::Atomic(action) => {
                *observed_atomic += 1;
                nodes.push(ActionTreeNode::Atomic(ActionCostKind::from_action(action)));
            }
            TransitionBody::Composite(child) => {
                nodes.push(ActionTreeNode::Composite(project_action_nodes_bounded(
                    child,
                    observed_atomic,
                )));
            }
        }
    }
    nodes
}

impl RoutingPolicy {
    /// Summarize native counts, LLM counts, total declared atomic `Transition`
    /// counts, and the static per-transition LLM token budget sum across a
    /// validated `WorkflowNet`.
    ///
    /// Composite transitions are traversed recursively so every declared nested
    /// atomic [`WorkflowAction`] is counted once, stopping projection as soon
    /// as `u16::MAX + 1` atomic transitions have been observed. The resulting
    /// `max_llm_token_budget` is a static sum across declared transitions and
    /// does not bound dynamic re-execution in cyclic feedback loops.
    ///
    /// # Errors
    ///
    /// Returns [`CostSummaryError::TransitionCountOverflow`] when the total
    /// atomic `Transition` count across nested scopes exceeds `u16::MAX`.
    pub fn summarize_workflow<G>(
        &self,
        workflow: &WorkflowNet<WorkflowAction, G>,
    ) -> Result<WorkflowCostSummary, CostSummaryError> {
        let mut observed_atomic = 0usize;
        let nodes = project_action_nodes_bounded(workflow, &mut observed_atomic);
        summarize_action_nodes(self, &nodes).ok_or(CostSummaryError::TransitionCountOverflow)
    }
}

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for WorkflowCostSummary {
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("WorkflowCostSummary")
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "title": "WorkflowCostSummary",
            "description": "Static per-transition accounting summary for a WorkflowNet. JSON Schema enforces field bounds and zero/positive LLM budget coupling; exact arithmetic sum (native_transitions + llm_transitions == total_transitions) and per-transition scaling (llm_transitions <= max_llm_token_budget <= llm_transitions * 2000000) are enforced during domain validation.",
            "properties": {
                "native_transitions": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 65535
                },
                "llm_transitions": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 65535
                },
                "total_transitions": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 65535
                },
                "max_llm_token_budget": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 131_070_000_000_u64
                }
            },
            "required": [
                "native_transitions",
                "llm_transitions",
                "total_transitions",
                "max_llm_token_budget"
            ],
            "additionalProperties": false,
            "oneOf": [
                {
                    "properties": {
                        "llm_transitions": { "const": 0 },
                        "max_llm_token_budget": { "const": 0 }
                    }
                },
                {
                    "properties": {
                        "llm_transitions": { "minimum": 1 },
                        "total_transitions": { "minimum": 1 },
                        "max_llm_token_budget": { "minimum": 1 }
                    }
                }
            ]
        })
    }
}

#[cfg(feature = "schemars")]
#[derive(schemars::JsonSchema)]
#[schemars(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[expect(dead_code, reason = "variants exist to derive JsonSchema outside verin::verus!")]
enum ActionExecutionPlanSchema {
    Native { operation: NativeOperation },
    Llm { capability: CapabilityClass, route: ModelRoute },
}

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for ActionExecutionPlan {
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("ActionExecutionPlan")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <ActionExecutionPlanSchema as schemars::JsonSchema>::json_schema(generator)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for ActionExecutionPlan {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        if serializer.is_human_readable() {
            match self {
                Self::Native { operation } => {
                    let mut map = serializer.serialize_map(Some(2))?;
                    map.serialize_entry("kind", "native")?;
                    map.serialize_entry("operation", operation)?;
                    map.end()
                }
                Self::Llm { capability, route } => {
                    let mut map = serializer.serialize_map(Some(3))?;
                    map.serialize_entry("kind", "llm")?;
                    map.serialize_entry("capability", capability)?;
                    map.serialize_entry("route", route)?;
                    map.end()
                }
            }
        } else {
            match self {
                Self::Native { operation } => serializer.serialize_newtype_variant(
                    "ActionExecutionPlan",
                    0,
                    "native",
                    operation,
                ),
                Self::Llm { capability, route } => serializer.serialize_newtype_variant(
                    "ActionExecutionPlan",
                    1,
                    "llm",
                    &(capability, route),
                ),
            }
        }
    }
}

#[cfg(feature = "serde")]
const MAX_SERDE_DIAGNOSTIC_BYTES: usize = 64;

#[cfg(feature = "serde")]
const EXECUTION_PLAN_FIELDS: &[&str] = &["kind", "operation", "capability", "route"];

#[cfg(feature = "serde")]
const EXECUTION_PLAN_VARIANTS: &[&str] = &["native", "llm"];

#[cfg(feature = "serde")]
const fn bounded_serde_label(raw: &str) -> &str {
    if raw.len() <= MAX_SERDE_DIAGNOSTIC_BYTES { raw } else { "<oversized>" }
}

#[cfg(feature = "serde")]
#[derive(Clone, Copy)]
enum PlanField {
    Kind,
    Operation,
    Capability,
    Route,
}

#[cfg(feature = "serde")]
#[derive(Clone, Copy)]
enum PlanKind {
    Native,
    Llm,
}

#[cfg(feature = "serde")]
fn next_plan_field<'de, M>(map: &mut M) -> Result<Option<PlanField>, M::Error>
where
    M: serde::de::MapAccess<'de>,
{
    struct FieldSeed;

    impl<'de> serde::de::DeserializeSeed<'de> for FieldSeed {
        type Value = PlanField;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct FieldVisitor;

            impl serde::de::Visitor<'_> for FieldVisitor {
                type Value = PlanField;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(
                        "an ActionExecutionPlan field (`kind`, `operation`, `capability`, or `route`)",
                    )
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    match value {
                        "kind" => Ok(PlanField::Kind),
                        "operation" => Ok(PlanField::Operation),
                        "capability" => Ok(PlanField::Capability),
                        "route" => Ok(PlanField::Route),
                        other => Err(serde::de::Error::unknown_field(
                            bounded_serde_label(other),
                            EXECUTION_PLAN_FIELDS,
                        )),
                    }
                }
            }

            deserializer.deserialize_identifier(FieldVisitor)
        }
    }

    map.next_key_seed(FieldSeed)
}

#[cfg(feature = "serde")]
fn next_plan_kind<'de, M>(map: &mut M) -> Result<PlanKind, M::Error>
where
    M: serde::de::MapAccess<'de>,
{
    struct KindSeed;

    impl<'de> serde::de::DeserializeSeed<'de> for KindSeed {
        type Value = PlanKind;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct KindVisitor;

            impl serde::de::Visitor<'_> for KindVisitor {
                type Value = PlanKind;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("an ActionExecutionPlan kind (`native` or `llm`)")
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    match value {
                        "native" => Ok(PlanKind::Native),
                        "llm" => Ok(PlanKind::Llm),
                        other => Err(serde::de::Error::unknown_variant(
                            bounded_serde_label(other),
                            EXECUTION_PLAN_VARIANTS,
                        )),
                    }
                }
            }

            deserializer.deserialize_str(KindVisitor)
        }
    }

    map.next_value_seed(KindSeed)
}

#[cfg(feature = "serde")]
fn deserialize_execution_plan_map<'de, D>(deserializer: D) -> Result<ActionExecutionPlan, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ActionExecutionPlanMapVisitor;

    impl<'de> serde::de::Visitor<'de> for ActionExecutionPlanMapVisitor {
        type Value = ActionExecutionPlan;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a tagged ActionExecutionPlan object with kind `native` or `llm`")
        }

        fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let mut kind: Option<PlanKind> = None;
            let mut operation: Option<NativeOperation> = None;
            let mut capability: Option<CapabilityClass> = None;
            let mut route: Option<ModelRoute> = None;

            while let Some(field) = next_plan_field(&mut map)? {
                match field {
                    PlanField::Kind => {
                        if kind.is_some() {
                            return Err(serde::de::Error::duplicate_field("kind"));
                        }
                        kind = Some(next_plan_kind(&mut map)?);
                    }
                    PlanField::Operation => {
                        if operation.is_some() {
                            return Err(serde::de::Error::duplicate_field("operation"));
                        }
                        operation = Some(map.next_value()?);
                    }
                    PlanField::Capability => {
                        if capability.is_some() {
                            return Err(serde::de::Error::duplicate_field("capability"));
                        }
                        capability = Some(map.next_value()?);
                    }
                    PlanField::Route => {
                        if route.is_some() {
                            return Err(serde::de::Error::duplicate_field("route"));
                        }
                        route = Some(map.next_value()?);
                    }
                }
            }

            let kind = kind.ok_or_else(|| serde::de::Error::missing_field("kind"))?;
            match kind {
                PlanKind::Native => {
                    if capability.is_some() {
                        return Err(serde::de::Error::unknown_field(
                            "capability",
                            &["kind", "operation"],
                        ));
                    }
                    if route.is_some() {
                        return Err(serde::de::Error::unknown_field(
                            "route",
                            &["kind", "operation"],
                        ));
                    }
                    let operation =
                        operation.ok_or_else(|| serde::de::Error::missing_field("operation"))?;
                    Ok(ActionExecutionPlan::Native { operation })
                }
                PlanKind::Llm => {
                    if operation.is_some() {
                        return Err(serde::de::Error::unknown_field(
                            "operation",
                            &["kind", "capability", "route"],
                        ));
                    }
                    let capability =
                        capability.ok_or_else(|| serde::de::Error::missing_field("capability"))?;
                    let route = route.ok_or_else(|| serde::de::Error::missing_field("route"))?;
                    Ok(ActionExecutionPlan::Llm { capability, route })
                }
            }
        }
    }

    deserializer.deserialize_map(ActionExecutionPlanMapVisitor)
}

#[cfg(feature = "serde")]
fn deserialize_execution_plan_enum<'de, D>(deserializer: D) -> Result<ActionExecutionPlan, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Clone, Copy)]
    enum CompactPlanVariant {
        Native,
        Llm,
    }

    impl<'de> serde::Deserialize<'de> for CompactPlanVariant {
        fn deserialize<D2>(deserializer: D2) -> Result<Self, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            struct CompactPlanVariantVisitor;

            impl serde::de::Visitor<'_> for CompactPlanVariantVisitor {
                type Value = CompactPlanVariant;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("an ActionExecutionPlan variant (`native`/0 or `llm`/1)")
                }

                fn visit_u32<E>(self, value: u32) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    match value {
                        0 => Ok(CompactPlanVariant::Native),
                        1 => Ok(CompactPlanVariant::Llm),
                        other => Err(serde::de::Error::invalid_value(
                            serde::de::Unexpected::Unsigned(u64::from(other)),
                            &self,
                        )),
                    }
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    match value {
                        "native" => Ok(CompactPlanVariant::Native),
                        "llm" => Ok(CompactPlanVariant::Llm),
                        other => Err(serde::de::Error::unknown_variant(
                            bounded_serde_label(other),
                            EXECUTION_PLAN_VARIANTS,
                        )),
                    }
                }
            }

            deserializer.deserialize_identifier(CompactPlanVariantVisitor)
        }
    }

    struct ActionExecutionPlanEnumVisitor;

    impl<'de> serde::de::Visitor<'de> for ActionExecutionPlanEnumVisitor {
        type Value = ActionExecutionPlan;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a compact ActionExecutionPlan enum (`native` or `llm`)")
        }

        fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::EnumAccess<'de>,
        {
            use serde::de::VariantAccess;

            let (variant, access) = data.variant::<CompactPlanVariant>()?;
            match variant {
                CompactPlanVariant::Native => {
                    let operation = access.newtype_variant::<NativeOperation>()?;
                    Ok(ActionExecutionPlan::Native { operation })
                }
                CompactPlanVariant::Llm => {
                    let (capability, route) =
                        access.newtype_variant::<(CapabilityClass, ModelRoute)>()?;
                    Ok(ActionExecutionPlan::Llm { capability, route })
                }
            }
        }
    }

    deserializer.deserialize_enum(
        "ActionExecutionPlan",
        EXECUTION_PLAN_VARIANTS,
        ActionExecutionPlanEnumVisitor,
    )
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ActionExecutionPlan {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            deserialize_execution_plan_map(deserializer)
        } else {
            deserialize_execution_plan_enum(deserializer)
        }
    }
}

#[cfg(feature = "proptest")]
impl proptest::arbitrary::Arbitrary for WorkflowCostSummary {
    type Parameters = ();
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with((): Self::Parameters) -> Self::Strategy {
        use proptest::prelude::*;

        (0u16..=u16::MAX)
            .prop_flat_map(|total| {
                let llm_strategy = prop_oneof![Just(0u16), 0u16..=total];
                (Just(total), llm_strategy)
            })
            .prop_flat_map(|(total, llm)| {
                let native = total - llm;
                let budget_strategy = if llm == 0 {
                    Just(0u64).boxed()
                } else {
                    let min_budget = u64::from(llm);
                    let max_budget = u64::from(llm) * u64::from(MAX_TOKEN_BUDGET);
                    (min_budget..=max_budget).boxed()
                };
                (Just(native), Just(llm), Just(total), budget_strategy)
            })
            .prop_filter_map(
                "constructive WorkflowCostSummary parameters satisfy invariants",
                |(native, llm, total, budget)| Self::try_new(native, llm, total, budget).ok(),
            )
            .boxed()
    }
}

#[cfg(feature = "proptest")]
impl proptest::arbitrary::Arbitrary for ActionExecutionPlan {
    type Parameters = ();
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with((): Self::Parameters) -> Self::Strategy {
        use proptest::prelude::*;

        prop_oneof![
            any::<NativeOperation>().prop_map(|operation| Self::Native { operation }),
            (any::<CapabilityClass>(), any::<ModelRoute>())
                .prop_map(|(capability, route)| Self::Llm { capability, route }),
        ]
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

    use super::{
        ActionExecutionPlan, CostSummaryError, MAX_WORKFLOW_TOKEN_BUDGET, ModelRoute,
        RoutingPolicy, WorkflowCostSummary, WorkflowCostSummaryError,
    };
    use crate::action::{
        CapabilityClass, MAX_TOKEN_BUDGET, ModelName, NativeOperation, ProviderFamily, StepLabel,
        TokenBudget, WorkflowAction,
    };
    use crate::combinators::{composite_step, sequence};

    fn route(provider: ProviderFamily, raw_model: &str, budget: TokenBudget) -> Option<ModelRoute> {
        ModelName::try_new(raw_model.to_owned())
            .ok()
            .map(|model| ModelRoute::new(provider, model, budget))
    }

    fn sample_policy() -> Option<RoutingPolicy> {
        let plan = route(ProviderFamily::OpenAi, "gpt-5.4", TokenBudget::const_new::<64_000>());
        let implement =
            route(ProviderFamily::CodexCli, "gpt-5.4-codex", TokenBudget::const_new::<128_000>());
        let review =
            route(ProviderFamily::Gemini, "gemini-2.5-pro", TokenBudget::const_new::<96_000>());
        let fixup = route(
            ProviderFamily::Anthropic,
            "claude-sonnet-4-6",
            TokenBudget::const_new::<48_000>(),
        );
        let summarize = route(
            ProviderFamily::AntigravityCli,
            "gemini-2.5-flash",
            TokenBudget::const_new::<16_000>(),
        );
        plan.zip(implement).zip(review).zip(fixup).zip(summarize).map(
            |((((plan_r, impl_r), review_r), fixup_r), sum_r)| {
                RoutingPolicy::new(plan_r, impl_r, review_r, fixup_r, sum_r)
            },
        )
    }

    fn native_action(label: &str, op: NativeOperation) -> Option<WorkflowAction> {
        StepLabel::try_new(label.to_owned()).ok().map(|lbl| WorkflowAction::native(lbl, op))
    }

    fn llm_action(label: &str, cap: CapabilityClass) -> Option<WorkflowAction> {
        StepLabel::try_new(label.to_owned()).ok().map(|lbl| WorkflowAction::llm(lbl, cap))
    }

    fn repeat_composite(
        child: &WorkflowNet<WorkflowAction>,
        count: u16,
    ) -> Option<WorkflowNet<WorkflowAction>> {
        let places: Option<Vec<PlaceId>> =
            (1..=count + 1).map(|i| PlaceId::try_new(i).ok()).collect();
        places.and_then(|places| {
            let transitions: Option<Vec<Transition<WorkflowAction>>> = (1..=count)
                .map(|i| {
                    TransitionId::try_new(i).ok().and_then(|tid| {
                        let input = InputPort::dependency(places[usize::from(i - 1)], None);
                        let output = places[usize::from(i)];
                        Transition::try_composite(tid, vec![input], vec![output], child.clone())
                            .ok()
                    })
                })
                .collect();
            let entry = places[0];
            let exit = places[usize::from(count)];
            transitions
                .and_then(|trs| PetriNet::try_new(places, trs).ok())
                .and_then(|net| WorkflowNet::try_new(net, entry, exit, Vec::new()).ok())
        })
    }

    mod model_route {
        use super::*;

        #[test]
        fn exposes_accessors_and_into_parts() {
            let checked =
                route(ProviderFamily::Gemini, "gemini-2.5-pro", TokenBudget::const_new::<50_000>())
                    .map(|r| {
                        assert_eq!(*r.provider(), ProviderFamily::Gemini);
                        assert_eq!(r.model().as_str(), "gemini-2.5-pro");
                        assert_eq!(r.token_budget().as_u32(), 50_000);
                        let (p, m, b) = r.into_parts();
                        assert_eq!(p, ProviderFamily::Gemini);
                        assert_eq!(m.as_str(), "gemini-2.5-pro");
                        assert_eq!(b.as_u32(), 50_000);
                    });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_fields_and_zero_budget() {
            let checked = route(
                ProviderFamily::OpenAi,
                "gpt-5.4",
                TokenBudget::const_new::<10_000>(),
            )
            .map(|r| {
                let encoded = serde_json::to_string(&r);
                assert_eq!(
                    encoded.ok().and_then(|raw| serde_json::from_str::<ModelRoute>(&raw).ok()),
                    Some(r)
                );
                assert!(
                    serde_json::from_str::<ModelRoute>(
                        r#"{"provider":"openai","model":"gpt-5.4","token_budget":0}"#
                    )
                    .is_err()
                );
                assert!(
                    serde_json::from_str::<ModelRoute>(
                        r#"{"provider":"openai","model":"gpt-5.4","token_budget":10,"extra":1}"#
                    )
                    .is_err()
                );
                assert!(serde_json::from_str::<ModelRoute>(r#"["openai","gpt-5.4",10]"#).is_err());
                assert!(serde_json::from_str::<ModelRoute>("123").is_err());
            });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(ModelRoute);
            assert!(schema.as_object().is_some());
        }
    }

    mod action_execution_plan {
        use super::*;

        #[test]
        fn reports_zero_for_native_and_route_budget_for_llm() {
            let checked = route(
                ProviderFamily::OpenAi,
                "gpt-5.4",
                TokenBudget::const_new::<42_000>(),
            )
            .map(|r| {
                let native =
                    ActionExecutionPlan::Native { operation: NativeOperation::FormatCheck };
                assert_eq!(native.token_cost_bound(), 0);

                let llm = ActionExecutionPlan::Llm { capability: CapabilityClass::Plan, route: r };
                assert_eq!(llm.token_cost_bound(), 42_000);
            });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_invalid_and_duplicate_fields() {
            let checked =
                route(ProviderFamily::Gemini, "gemini-2.5-pro", TokenBudget::const_new::<80_000>())
                    .map(|r| {
                        let native =
                            ActionExecutionPlan::Native { operation: NativeOperation::VerifyGate };
                        let native_json = serde_json::to_string(&native);
                        assert_eq!(
                            native_json.as_deref().ok(),
                            Some(r#"{"kind":"native","operation":"verify_gate"}"#)
                        );
                        assert_eq!(
                            native_json.ok().and_then(|raw| {
                                serde_json::from_str::<ActionExecutionPlan>(&raw).ok()
                            }),
                            Some(native)
                        );

                        let llm = ActionExecutionPlan::Llm {
                            capability: CapabilityClass::Review,
                            route: r,
                        };
                        let llm_json = serde_json::to_string(&llm);
                        assert_eq!(
                            llm_json.ok().and_then(|raw| {
                                serde_json::from_str::<ActionExecutionPlan>(&raw).ok()
                            }),
                            Some(llm)
                        );

                        let route_json = r#"{"provider":"gemini","model":"gemini-2.5-pro","token_budget":80000}"#;
                        let invalid_payloads = [
                            "123".to_owned(),
                            r#"["native","verify_gate"]"#.to_owned(),
                            r"{1:2}".to_owned(),
                            r#"{"operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"native","kind":"llm","operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":123,"operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"bogus","operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"native"}"#.to_owned(),
                            r#"{"kind":"native","operation":"verify_gate","operation":"lint_check"}"#.to_owned(),
                            r#"{"kind":"native","operation":"bogus"}"#.to_owned(),
                            r#"{"kind":"native","operation":"verify_gate","capability":"plan"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"native","operation":"verify_gate","route":{route_json}}}"#),
                            r#"{"kind":"native","operation":"verify_gate","extra":true}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","route":{route_json}}}"#),
                            r#"{"kind":"llm","capability":"plan"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","capability":"review","route":{route_json}}}"#),
                            alloc::format!(r#"{{"kind":"llm","capability":"bogus","route":{route_json}}}"#),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","route":{route_json},"route":{route_json}}}"#),
                            r#"{"kind":"llm","capability":"plan","route":123}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","route":{route_json},"operation":"verify_gate"}}"#),
                        ];
                        for payload in &invalid_payloads {
                            assert!(
                                serde_json::from_str::<ActionExecutionPlan>(payload).is_err(),
                                "expected invalid ActionExecutionPlan JSON to be rejected: {payload}"
                            );
                        }

                        let oversized_key = "k".repeat(256);
                        let oversized_key_json = alloc::format!(
                            r#"{{"kind":"native","operation":"verify_gate","{oversized_key}":1}}"#
                        );
                        let key_err =
                            serde_json::from_str::<ActionExecutionPlan>(&oversized_key_json)
                                .err()
                                .map(|err| err.to_string());
                        assert!(key_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
                        assert!(
                            key_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_key))
                        );

                        let oversized_kind = "x".repeat(256);
                        let oversized_kind_json = alloc::format!(
                            r#"{{"kind":"{oversized_kind}","operation":"verify_gate"}}"#
                        );
                        let kind_err =
                            serde_json::from_str::<ActionExecutionPlan>(&oversized_kind_json)
                                .err()
                                .map(|err| err.to_string());
                        assert!(kind_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
                        assert!(
                            kind_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_kind))
                        );

                        let non_string_key =
                            ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                                core::iter::once((1u32, 2u32)),
                            );
                        let non_str_err =
                            <ActionExecutionPlan as ::serde::Deserialize>::deserialize(non_string_key)
                                .err()
                                .map(|err| err.to_string());
                        assert!(
                            non_str_err
                                .as_deref()
                                .is_some_and(|msg| msg.contains("ActionExecutionPlan field"))
                        );
                    });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(ActionExecutionPlan);
            assert!(schema.as_object().is_some());
        }

        mod token_cost_bound {
            use super::*;

            #[test]
            fn returns_zero_for_native_and_route_budget_for_llm() {
                let checked =
                    route(ProviderFamily::OpenAi, "gpt-5.4", TokenBudget::const_new::<42_000>())
                        .map(|r| {
                            let native = ActionExecutionPlan::Native {
                                operation: NativeOperation::FormatCheck,
                            };
                            assert_eq!(native.token_cost_bound(), 0);

                            let llm = ActionExecutionPlan::Llm {
                                capability: CapabilityClass::Plan,
                                route: r,
                            };
                            assert_eq!(llm.token_cost_bound(), 42_000);
                        });
                assert_eq!(checked, Some(()));
            }
        }

        #[cfg(feature = "serde")]
        mod serde {
            use super::*;

            mod serialize {
                use super::*;
                use crate::compact_codec::{BinToken, encode_tokens};

                #[test]
                fn serializes_human_readable_json_and_compact_tuple_variants() {
                    let checked = route(
                        ProviderFamily::Gemini,
                        "gemini-2.5-pro",
                        TokenBudget::const_new::<96_000>(),
                    )
                    .map(|r| {
                        let native =
                            ActionExecutionPlan::Native { operation: NativeOperation::FormatCheck };
                        assert_eq!(
                            serde_json::to_string(&native).ok().as_deref(),
                            Some(r#"{"kind":"native","operation":"format_check"}"#)
                        );
                        assert!(encode_tokens(&native, true, None).is_ok());
                        assert_eq!(
                            encode_tokens(&native, false, None),
                            Ok(vec![BinToken::U32(0), BinToken::Str("format_check".to_owned())])
                        );
                        for fail_step in 0..=4 {
                            assert!(encode_tokens(&native, true, Some(fail_step)).is_err());
                        }
                        assert!(encode_tokens(&native, false, Some(0)).is_err());

                        let llm = ActionExecutionPlan::Llm {
                            capability: CapabilityClass::Review,
                            route: r,
                        };
                        assert_eq!(
                            serde_json::to_string(&llm).ok().as_deref(),
                            Some(
                                r#"{"kind":"llm","capability":"review","route":{"provider":"gemini","model":"gemini-2.5-pro","token_budget":96000}}"#
                            )
                        );
                        assert!(encode_tokens(&llm, true, None).is_ok());
                        assert_eq!(
                            encode_tokens(&llm, false, None),
                            Ok(vec![
                                BinToken::U32(1),
                                BinToken::Str("review".to_owned()),
                                BinToken::Str("gemini".to_owned()),
                                BinToken::Str("gemini-2.5-pro".to_owned()),
                                BinToken::U32(96_000),
                            ])
                        );
                        for fail_step in 0..=6 {
                            assert!(encode_tokens(&llm, true, Some(fail_step)).is_err());
                        }
                        for fail_step in 0..=2 {
                            assert!(encode_tokens(&llm, false, Some(fail_step)).is_err());
                        }
                    });
                    assert_eq!(checked, Some(()));
                }
            }
            mod deserialize {
                use super::*;
                use crate::compact_codec::{
                    BinToken, decode_tokens, decode_tokens_with_mode, encode_tokens,
                };

                #[test]
                fn deserializes_compact_variants_and_rejects_invalid_discriminators() {
                    let checked = route(
                        ProviderFamily::Gemini,
                        "gemini-2.5-pro",
                        TokenBudget::const_new::<96_000>(),
                    )
                    .map(|r| {
                        let native =
                            ActionExecutionPlan::Native { operation: NativeOperation::FormatCheck };
                        let llm = ActionExecutionPlan::Llm {
                            capability: CapabilityClass::Review,
                            route: r,
                        };
                        for plan in [&native, &llm] {
                            let tokens = encode_tokens(plan, false, None).ok();
                            assert_eq!(
                                tokens.and_then(|t| decode_tokens::<ActionExecutionPlan>(t).ok()),
                                Some(plan.clone())
                            );
                        }

                        assert_eq!(
                            decode_tokens::<ActionExecutionPlan>(vec![
                                BinToken::Str("native".to_owned()),
                                BinToken::Str("format_check".to_owned()),
                            ]),
                            Ok(native)
                        );
                        assert_eq!(
                            decode_tokens::<ActionExecutionPlan>(vec![
                                BinToken::Str("llm".to_owned()),
                                BinToken::Str("review".to_owned()),
                                BinToken::Str("gemini".to_owned()),
                                BinToken::Str("gemini-2.5-pro".to_owned()),
                                BinToken::U32(96_000),
                            ]),
                            Ok(llm)
                        );

                        let valid_llm_compact = vec![
                            BinToken::U32(1),
                            BinToken::Str("review".to_owned()),
                            BinToken::Str("gemini".to_owned()),
                            BinToken::Str("gemini-2.5-pro".to_owned()),
                            BinToken::U32(96_000),
                        ];
                        let mut invalid_llm_capability = valid_llm_compact.clone();
                        invalid_llm_capability[1] = BinToken::Str("bogus".to_owned());
                        let mut invalid_llm_provider = valid_llm_compact;
                        invalid_llm_provider[2] = BinToken::U32(99);

                        let invalid_compact = [
                            vec![BinToken::NotEnum],
                            vec![BinToken::U32(2), BinToken::Str("format_check".to_owned())],
                            vec![BinToken::U16(0), BinToken::Str("format_check".to_owned())],
                            vec![
                                BinToken::Str("bogus".to_owned()),
                                BinToken::Str("format_check".to_owned()),
                            ],
                            vec![BinToken::U32(0), BinToken::Str("bogus".to_owned())],
                            invalid_llm_capability,
                            invalid_llm_provider,
                        ];
                        for bad in invalid_compact {
                            assert!(decode_tokens::<ActionExecutionPlan>(bad).is_err());
                        }
                        assert!(
                            decode_tokens_with_mode::<ActionExecutionPlan>(
                                vec![BinToken::U32(0)],
                                true,
                            )
                            .is_err()
                        );
                        let oversized = "x".repeat(256);
                        let oversized_err = decode_tokens::<ActionExecutionPlan>(vec![
                            BinToken::Str(oversized),
                            BinToken::Str("format_check".to_owned()),
                        ])
                        .err()
                        .map(|e| e.to_string());
                        assert!(
                            oversized_err.as_deref().is_some_and(|m| m.contains("<oversized>"))
                        );
                    });
                    assert_eq!(checked, Some(()));
                }

                #[test]
                fn rejects_truncated_compact_variants() {
                    let truncated = [
                        vec![],
                        vec![BinToken::U32(0)],
                        vec![BinToken::U32(1)],
                        vec![BinToken::U32(1), BinToken::Str("review".to_owned())],
                    ];
                    for bad in truncated {
                        assert!(decode_tokens::<ActionExecutionPlan>(bad).is_err());
                    }
                }

                #[test]
                fn deserializes_strict_json_and_rejects_malformed_and_numeric_discriminators() {
                    let checked = route(
                        ProviderFamily::Gemini,
                        "gemini-2.5-pro",
                        TokenBudget::const_new::<80_000>(),
                    )
                    .map(|r| {
                        let native =
                            ActionExecutionPlan::Native { operation: NativeOperation::VerifyGate };
                        let llm = ActionExecutionPlan::Llm {
                            capability: CapabilityClass::Review,
                            route: r,
                        };
                        for plan in [&native, &llm] {
                            let json = serde_json::to_string(plan).ok();
                            assert_eq!(
                                json.and_then(|raw| {
                                    serde_json::from_str::<ActionExecutionPlan>(&raw).ok()
                                }),
                                Some(plan.clone())
                            );
                        }

                        let route_json =
                            r#"{"provider":"gemini","model":"gemini-2.5-pro","token_budget":80000}"#;
                        let invalid = [
                            "123".to_owned(),
                            r#"["native","verify_gate"]"#.to_owned(),
                            r#"{"kind":0,"operation":"verify_gate"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":1,"capability":"review","route":{route_json}}}"#),
                            r#"{"operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"native","kind":"llm","operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"bogus","operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"native"}"#.to_owned(),
                            r#"{"kind":"native","operation":"verify_gate","operation":"lint_check"}"#.to_owned(),
                            r#"{"kind":"native","operation":"bogus"}"#.to_owned(),
                            r#"{"kind":"native","operation":"verify_gate","capability":"plan"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"native","operation":"verify_gate","route":{route_json}}}"#),
                            r#"{"kind":"native","operation":"verify_gate","extra":true}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","route":{route_json}}}"#),
                            r#"{"kind":"llm","capability":"plan"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","capability":"review","route":{route_json}}}"#),
                            alloc::format!(r#"{{"kind":"llm","capability":"bogus","route":{route_json}}}"#),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","route":{route_json},"route":{route_json}}}"#),
                            r#"{"kind":"llm","capability":"plan","route":123}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","route":{route_json},"operation":"verify_gate"}}"#),
                        ];
                        for payload in &invalid {
                            assert!(serde_json::from_str::<ActionExecutionPlan>(payload).is_err());
                        }
                        let oversized = "k".repeat(256);
                        let oversized_key = alloc::format!(
                            r#"{{"kind":"native","operation":"verify_gate","{oversized}":1}}"#
                        );
                        assert!(
                            serde_json::from_str::<ActionExecutionPlan>(&oversized_key)
                                .err()
                                .map(|e| e.to_string())
                                .as_deref()
                                .is_some_and(|m| m.contains("<oversized>"))
                        );
                        let oversized_kind = alloc::format!(
                            r#"{{"kind":"{oversized}","operation":"verify_gate"}}"#
                        );
                        assert!(
                            serde_json::from_str::<ActionExecutionPlan>(&oversized_kind)
                                .err()
                                .map(|e| e.to_string())
                                .as_deref()
                                .is_some_and(|m| m.contains("<oversized>"))
                        );
                        let non_string_key =
                            ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                                core::iter::once((1u32, 2u32)),
                            );
                        assert!(
                            <ActionExecutionPlan as ::serde::Deserialize>::deserialize(
                                non_string_key
                            )
                            .is_err()
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }
        }

        #[cfg(feature = "proptest")]
        mod proptest {
            use super::*;

            mod arbitrary {
                use super::*;

                #[expect(
                    clippy::module_inception,
                    reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
                )]
                mod arbitrary {
                    use super::*;

                    mod arbitrary_with {
                        use ::proptest::prelude::Arbitrary;
                        use ::proptest::strategy::{Strategy, ValueTree};
                        use ::proptest::test_runner::TestRunner;

                        use super::*;

                        #[test]
                        fn generates_both_native_and_llm_plans_deterministically() {
                            let strategy = <ActionExecutionPlan as Arbitrary>::arbitrary_with(());
                            let mut runner = TestRunner::deterministic();
                            let mut saw_native = false;
                            let mut saw_llm = false;
                            for _ in 0..32 {
                                let generated = strategy.new_tree(&mut runner).map(|tree| {
                                    let plan = tree.current();
                                    match plan {
                                        ActionExecutionPlan::Native { .. } => {
                                            assert_eq!(plan.token_cost_bound(), 0);
                                            saw_native = true;
                                        }
                                        ActionExecutionPlan::Llm { .. } => {
                                            assert!(plan.token_cost_bound() >= 1);
                                            assert!(plan.token_cost_bound() <= MAX_TOKEN_BUDGET);
                                            saw_llm = true;
                                        }
                                    }
                                });
                                assert_eq!(generated, Ok(()));
                            }
                            assert!(saw_native);
                            assert!(saw_llm);
                        }
                    }
                }
            }
        }
    }

    mod routing_policy {
        use super::*;

        #[test]
        fn routes_every_capability_and_resolves_native_and_llm_actions() {
            let checked = sample_policy().map(|policy| {
                assert_eq!(policy.route_for(CapabilityClass::Plan), policy.plan());
                assert_eq!(policy.route_for(CapabilityClass::Implement), policy.implement());
                assert_eq!(policy.route_for(CapabilityClass::Review), policy.review());
                assert_eq!(policy.route_for(CapabilityClass::Fixup), policy.fixup());
                assert_eq!(policy.route_for(CapabilityClass::Summarize), policy.summarize());

                for &op in NativeOperation::members() {
                    let action = native_action("native-step", op);
                    assert_eq!(
                        action.as_ref().map(|a| policy.resolve_action(a)),
                        Some(ActionExecutionPlan::Native { operation: op })
                    );
                }

                for &cap in CapabilityClass::members() {
                    let action = llm_action("llm-step", cap);
                    let expected = ActionExecutionPlan::Llm {
                        capability: cap,
                        route: policy.route_for(cap).clone(),
                    };
                    assert_eq!(action.as_ref().map(|a| policy.resolve_action(a)), Some(expected));
                }

                let (plan, implement, review, fixup, summarize) = policy.into_parts();
                assert_eq!(plan.model().as_str(), "gpt-5.4");
                assert_eq!(implement.model().as_str(), "gpt-5.4-codex");
                assert_eq!(review.model().as_str(), "gemini-2.5-pro");
                assert_eq!(fixup.model().as_str(), "claude-sonnet-4-6");
                assert_eq!(summarize.model().as_str(), "gemini-2.5-flash");
            });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_missing_capability_or_unknown_field() {
            let checked = sample_policy().map(|policy| {
                let encoded = serde_json::to_string(&policy);
                assert_eq!(
                    encoded.ok().and_then(|raw| serde_json::from_str::<RoutingPolicy>(&raw).ok()),
                    Some(policy)
                );
                assert!(serde_json::from_str::<RoutingPolicy>(r#"{"plan":{}}"#).is_err());
                assert!(serde_json::from_str::<RoutingPolicy>("[]").is_err());
            });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(RoutingPolicy);
            assert!(schema.as_object().is_some());
        }

        mod route_for {
            use super::*;

            #[test]
            fn returns_exact_route_for_each_capability_class() {
                let checked = sample_policy().map(|policy| {
                    assert_eq!(policy.route_for(CapabilityClass::Plan), policy.plan());
                    assert_eq!(policy.route_for(CapabilityClass::Implement), policy.implement());
                    assert_eq!(policy.route_for(CapabilityClass::Review), policy.review());
                    assert_eq!(policy.route_for(CapabilityClass::Fixup), policy.fixup());
                    assert_eq!(policy.route_for(CapabilityClass::Summarize), policy.summarize());
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod resolve_action {
            use super::*;

            #[test]
            fn resolves_native_to_zero_token_plan_and_llm_to_routed_plan() {
                let checked = sample_policy().map(|policy| {
                    for &op in NativeOperation::members() {
                        let action = native_action("native-step", op);
                        assert_eq!(
                            action.as_ref().map(|a| policy.resolve_action(a)),
                            Some(ActionExecutionPlan::Native { operation: op })
                        );
                    }
                    for &cap in CapabilityClass::members() {
                        let action = llm_action("llm-step", cap);
                        let expected = ActionExecutionPlan::Llm {
                            capability: cap,
                            route: policy.route_for(cap).clone(),
                        };
                        assert_eq!(
                            action.as_ref().map(|a| policy.resolve_action(a)),
                            Some(expected)
                        );
                    }
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod summarize_workflow {
            use super::*;

            #[test]
            fn summarizes_pure_native_mixed_and_composite_workflows() {
                let checked = sample_policy()
                    .zip(native_action("setup", NativeOperation::WorktreeSetup))
                    .zip(llm_action("impl", CapabilityClass::Implement))
                    .zip(native_action("fmt", NativeOperation::FormatCheck))
                    .zip(llm_action("review", CapabilityClass::Review))
                    .map(|((((policy, setup), impl_step), fmt), review)| {
                        let pure_native = sequence(vec![setup.clone(), fmt.clone()]);
                        let native_summary =
                            pure_native.ok().and_then(|wf| policy.summarize_workflow(&wf).ok());
                        assert_eq!(
                            native_summary.map(|s| (
                                *s.native_transitions(),
                                *s.llm_transitions(),
                                *s.total_transitions(),
                                *s.max_llm_token_budget()
                            )),
                            Some((2, 0, 2, 0))
                        );

                        let child = sequence(vec![impl_step, fmt.clone()]).ok();
                        let wrapped = child.and_then(|c| composite_step(c).ok());
                        let mixed_summary =
                            wrapped.and_then(|wf| policy.summarize_workflow(&wf).ok());
                        assert_eq!(
                            mixed_summary.map(|s| (
                                *s.native_transitions(),
                                *s.llm_transitions(),
                                *s.total_transitions(),
                                *s.max_llm_token_budget()
                            )),
                            Some((1, 1, 2, 128_000))
                        );

                        // Outer net with both atomic and composite transitions.
                        let inner = sequence(vec![review, fmt]).ok();
                        let p1 = PlaceId::const_new::<1>();
                        let p2 = PlaceId::const_new::<2>();
                        let p3 = PlaceId::const_new::<3>();
                        let combined = inner.and_then(|child_wf| {
                            let t1 = Transition::try_atomic(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                setup,
                            )
                            .ok();
                            let t2 = Transition::try_composite(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                child_wf,
                            )
                            .ok();
                            t1.zip(t2)
                                .and_then(|(a, b)| {
                                    PetriNet::try_new(vec![p1, p2, p3], vec![a, b]).ok()
                                })
                                .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok())
                        });
                        let combined_summary =
                            combined.and_then(|wf| policy.summarize_workflow(&wf).ok());
                        assert_eq!(
                            combined_summary.map(|s| (
                                *s.native_transitions(),
                                *s.llm_transitions(),
                                *s.total_transitions(),
                                *s.max_llm_token_budget()
                            )),
                            Some((2, 1, 3, 96_000))
                        );
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_nested_composite_and_atomic_overflow_above_u16_max() {
                let checked = sample_policy()
                    .zip(native_action("step", NativeOperation::FormatCheck))
                    .map(|(policy, step)| {
                        // Build exact 65_535 atomic transitions via 255 * 255 + 510 = 65_535:
                        // First build 255 atomic transitions, then 255 composites = 65_025.
                        let leaf_255 = sequence(vec![step.clone(); 255]).ok();
                        let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite(wf, 255));
                        // 255 * 255 = 65_025; two copies = 130_050 > 65_535 (triggers merge overflow).
                        let merge_overflow =
                            mid_255.as_ref().and_then(|wf| repeat_composite(wf, 2));
                        assert_eq!(
                            merge_overflow.as_ref().map(|wf| policy.summarize_workflow(wf)),
                            Some(Err(CostSummaryError::TransitionCountOverflow))
                        );

                        // Wrapping the overflowing net inside another composite triggers child error propagation.
                        let nested_err = merge_overflow.and_then(|wf| composite_step(wf).ok());
                        assert_eq!(
                            nested_err.as_ref().map(|wf| policy.summarize_workflow(wf)),
                            Some(Err(CostSummaryError::TransitionCountOverflow))
                        );

                        // Exact 65_535 via 255 * 255 (65_025) + 255 + 255 = 65_535, followed by 1 atomic step -> atomic record_action overflow!
                        let atomic_overflow =
                            mid_255.zip(leaf_255).and_then(|(block_65025, block_255)| {
                                let p1 = PlaceId::const_new::<1>();
                                let p2 = PlaceId::const_new::<2>();
                                let p3 = PlaceId::const_new::<3>();
                                let p4 = PlaceId::const_new::<4>();
                                let p5 = PlaceId::const_new::<5>();
                                let t1 = Transition::try_composite(
                                    TransitionId::const_new::<1>(),
                                    vec![InputPort::dependency(p1, None)],
                                    vec![p2],
                                    block_65025,
                                )
                                .ok();
                                let t2 = Transition::try_composite(
                                    TransitionId::const_new::<2>(),
                                    vec![InputPort::dependency(p2, None)],
                                    vec![p3],
                                    block_255.clone(),
                                )
                                .ok();
                                let t3 = Transition::try_composite(
                                    TransitionId::const_new::<3>(),
                                    vec![InputPort::dependency(p3, None)],
                                    vec![p4],
                                    block_255,
                                )
                                .ok();
                                let t4 = Transition::try_atomic(
                                    TransitionId::const_new::<4>(),
                                    vec![InputPort::dependency(p4, None)],
                                    vec![p5],
                                    step,
                                )
                                .ok();
                                t1.zip(t2)
                                    .zip(t3)
                                    .zip(t4)
                                    .and_then(|(((tr1, tr2), tr3), tr4)| {
                                        PetriNet::try_new(
                                            vec![p1, p2, p3, p4, p5],
                                            vec![tr1, tr2, tr3, tr4],
                                        )
                                        .ok()
                                    })
                                    .and_then(|net| {
                                        WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
                                    })
                            });
                        assert_eq!(
                            atomic_overflow.as_ref().map(|wf| policy.summarize_workflow(wf)),
                            Some(Err(CostSummaryError::TransitionCountOverflow))
                        );
                    });
                assert_eq!(checked, Some(()));
            }

            fn count_projected_atomic(nodes: &[crate::routing::ActionTreeNode]) -> usize {
                nodes
                    .iter()
                    .map(|node| match node {
                        crate::routing::ActionTreeNode::Atomic(_) => 1,
                        crate::routing::ActionTreeNode::Composite(children) => {
                            count_projected_atomic(children)
                        }
                    })
                    .sum()
            }

            #[test]
            fn bounds_projection_at_u16_max_plus_one_for_million_action_workflow() {
                let checked = sample_policy()
                    .zip(native_action("step", NativeOperation::FormatCheck))
                    .map(|(policy, step)| {
                        let leaf_255 = sequence(vec![step; 255]).ok();
                        let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite(wf, 255));
                        // 255 * 255 * 16 = 1_040_400 atomic actions; projection stops at 65_536.
                        let huge = mid_255.as_ref().and_then(|wf| repeat_composite(wf, 16));
                        assert_eq!(
                            huge.as_ref().map(|wf| {
                                let mut observed = 0usize;
                                let nodes =
                                    crate::routing::project_action_nodes_bounded(wf, &mut observed);
                                (observed, count_projected_atomic(&nodes))
                            }),
                            Some((65_536usize, 65_536usize))
                        );
                        assert_eq!(
                            huge.as_ref().map(|wf| policy.summarize_workflow(wf)),
                            Some(Err(CostSummaryError::TransitionCountOverflow))
                        );

                        // Exact 65_535 atomic actions (255 * 255 + 255 + 255) succeeds.
                        let exact_max = mid_255.zip(leaf_255).and_then(|(b65025, b255)| {
                            let p1 = PlaceId::const_new::<1>();
                            let p2 = PlaceId::const_new::<2>();
                            let p3 = PlaceId::const_new::<3>();
                            let p4 = PlaceId::const_new::<4>();
                            let t1 = Transition::try_composite(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                b65025,
                            )
                            .ok();
                            let t2 = Transition::try_composite(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                b255.clone(),
                            )
                            .ok();
                            let t3 = Transition::try_composite(
                                TransitionId::const_new::<3>(),
                                vec![InputPort::dependency(p3, None)],
                                vec![p4],
                                b255,
                            )
                            .ok();
                            t1.zip(t2)
                                .zip(t3)
                                .and_then(|((tr1, tr2), tr3)| {
                                    PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr1, tr2, tr3])
                                        .ok()
                                })
                                .and_then(|net| WorkflowNet::try_new(net, p1, p4, Vec::new()).ok())
                        });
                        assert_eq!(
                            exact_max.as_ref().map(|wf| {
                                let mut observed = 0usize;
                                let nodes =
                                    crate::routing::project_action_nodes_bounded(wf, &mut observed);
                                (observed, count_projected_atomic(&nodes))
                            }),
                            Some((65_535usize, 65_535usize))
                        );
                        assert_eq!(
                            exact_max
                                .as_ref()
                                .and_then(|wf| policy.summarize_workflow(wf).ok())
                                .map(WorkflowCostSummary::into_parts),
                            Some((65_535, 0, 65_535, 0))
                        );
                    });
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod cost_summary_error {
        use super::*;

        #[test]
        fn displays_overflow_message_and_implements_error() {
            let err = CostSummaryError::TransitionCountOverflow;
            assert!(err.to_string().contains("u16"));
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }

    mod workflow_cost_summary {
        use super::*;

        #[test]
        fn enforces_cross_field_count_and_budget_invariants() {
            let zero = WorkflowCostSummary::zero();
            assert_eq!(zero.into_parts(), (0, 0, 0, 0));

            let valid = WorkflowCostSummary::try_new(3, 2, 5, 160_000);
            assert_eq!(valid.map(WorkflowCostSummary::into_parts), Ok((3, 2, 5, 160_000)));
            assert!(WorkflowCostSummary::try_new_all(3, 2, 5, 160_000).is_ok());
            assert!(WorkflowCostSummary::try_new_all_capped(4, 3, 2, 5, 160_000).is_ok());

            assert_eq!(
                WorkflowCostSummary::try_new(2, 2, 5, 10_000),
                Err(WorkflowCostSummaryError::TransitionCountMismatch)
            );
            assert_eq!(
                WorkflowCostSummary::try_new(2, 0, 2, 1),
                Err(WorkflowCostSummaryError::TokenBudgetMismatch)
            );
            assert_eq!(
                WorkflowCostSummary::try_new(0, 1, 1, 0),
                Err(WorkflowCostSummaryError::TokenBudgetMismatch)
            );
            assert_eq!(
                WorkflowCostSummary::try_new(0, 1, 1, u64::from(MAX_TOKEN_BUDGET) + 1),
                Err(WorkflowCostSummaryError::TokenBudgetMismatch)
            );
            assert!(WorkflowCostSummary::try_new(0, 0, 0, MAX_WORKFLOW_TOKEN_BUDGET + 1).is_err());
            assert!(WorkflowCostSummary::try_new_all(2, 0, 5, 1).is_err());
            assert!(WorkflowCostSummary::try_new_all_capped(1, 2, 0, 5, 1).is_err());
        }

        #[test]
        fn record_action_merge_and_summarize_actions_respect_limits_and_zero_native_cost() {
            let checked = sample_policy()
                .zip(native_action("fmt", NativeOperation::FormatCheck))
                .zip(llm_action("plan", CapabilityClass::Plan))
                .map(|((policy, native), llm)| {
                    let s0 = WorkflowCostSummary::zero();
                    let s1 = s0.record_action(&policy, &native);
                    assert_eq!(s1.map(WorkflowCostSummary::into_parts), Some((1, 0, 1, 0)));

                    let s2 = s1.and_then(|s| s.record_action(&policy, &llm));
                    assert_eq!(s2.map(WorkflowCostSummary::into_parts), Some((1, 1, 2, 64_000)));

                    let max_native = WorkflowCostSummary::try_new(u16::MAX, 0, u16::MAX, 0).ok();
                    assert_eq!(max_native.and_then(|s| s.record_action(&policy, &native)), None);

                    let merged = s1.zip(s2).and_then(|(a, b)| a.merge(b));
                    assert_eq!(
                        merged.map(WorkflowCostSummary::into_parts),
                        Some((2, 1, 3, 64_000))
                    );
                    assert_eq!(max_native.zip(s1).and_then(|(a, b)| a.merge(b)), None);

                    let slice = vec![native.clone(), llm, native.clone()];
                    let summarized = WorkflowCostSummary::summarize_actions(&policy, &slice);
                    assert_eq!(
                        summarized.map(WorkflowCostSummary::into_parts),
                        Some((2, 1, 3, 64_000))
                    );

                    let oversized = vec![native; usize::from(u16::MAX) + 1];
                    assert_eq!(WorkflowCostSummary::summarize_actions(&policy, &oversized), None);
                });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_inconsistent_wire_values() {
            let checked = WorkflowCostSummary::try_new(2, 1, 3, 64_000).map(|summary| {
                let encoded = serde_json::to_string(&summary);
                assert_eq!(
                    encoded
                        .ok()
                        .and_then(|raw| serde_json::from_str::<WorkflowCostSummary>(&raw).ok()),
                    Some(summary)
                );
                assert!(
                    serde_json::from_str::<WorkflowCostSummary>(
                        r#"{"native_transitions":2,"llm_transitions":0,"total_transitions":2,"max_llm_token_budget":10}"#
                    )
                    .is_err()
                );
                assert!(
                    serde_json::from_str::<WorkflowCostSummary>("[2,1,3,64000]").is_err()
                );
            });
            assert_eq!(checked, Ok(()));
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(WorkflowCostSummary);
            let root = schema.as_value();
            assert_eq!(
                root.get("title").and_then(serde_json::Value::as_str),
                Some("WorkflowCostSummary")
            );
            assert_eq!(
                root.get("additionalProperties").and_then(serde_json::Value::as_bool),
                Some(false)
            );
            assert_eq!(
                root.get("oneOf").and_then(serde_json::Value::as_array).map(Vec::len),
                Some(2)
            );
        }

        mod zero {
            use super::*;

            #[test]
            fn constructs_all_zero_summary() {
                assert_eq!(WorkflowCostSummary::zero().into_parts(), (0, 0, 0, 0));
            }
        }

        mod record_action {
            use super::*;

            #[test]
            fn records_native_llm_and_overflow_bounds() {
                let checked = sample_policy()
                    .zip(native_action("fmt", NativeOperation::FormatCheck))
                    .zip(llm_action("plan", CapabilityClass::Plan))
                    .map(|((policy, native), llm)| {
                        let s0 = WorkflowCostSummary::zero();
                        let s1 = s0.record_action(&policy, &native);
                        assert_eq!(s1.map(WorkflowCostSummary::into_parts), Some((1, 0, 1, 0)));

                        let s2 = s1.and_then(|s| s.record_action(&policy, &llm));
                        assert_eq!(
                            s2.map(WorkflowCostSummary::into_parts),
                            Some((1, 1, 2, 64_000))
                        );

                        let max_native =
                            WorkflowCostSummary::try_new(u16::MAX, 0, u16::MAX, 0).ok();
                        assert_eq!(
                            max_native.and_then(|s| s.record_action(&policy, &native)),
                            None
                        );
                        assert_eq!(max_native.and_then(|s| s.record_action(&policy, &llm)), None);
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod merge {
            use super::*;

            #[test]
            fn sums_valid_summaries_and_rejects_u16_overflow() {
                let checked = WorkflowCostSummary::try_new(2, 1, 3, 64_000)
                    .ok()
                    .zip(WorkflowCostSummary::try_new(1, 2, 3, 96_000).ok())
                    .zip(WorkflowCostSummary::try_new(u16::MAX, 0, u16::MAX, 0).ok())
                    .map(|((a, b), max_native)| {
                        assert_eq!(
                            a.merge(b).map(WorkflowCostSummary::into_parts),
                            Some((3, 3, 6, 160_000))
                        );
                        assert_eq!(max_native.merge(a), None);
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn accepts_exact_u16_max_sum_and_rejects_u16_max_plus_one() {
                let checked = WorkflowCostSummary::try_new(65_534, 0, 65_534, 0)
                    .ok()
                    .zip(WorkflowCostSummary::try_new(0, 1, 1, u64::from(MAX_TOKEN_BUDGET)).ok())
                    .zip(WorkflowCostSummary::try_new(1, 1, 2, u64::from(MAX_TOKEN_BUDGET)).ok())
                    .zip(
                        WorkflowCostSummary::try_new(
                            10_000,
                            20_000,
                            30_000,
                            20_000 * u64::from(MAX_TOKEN_BUDGET),
                        )
                        .ok(),
                    )
                    .zip(
                        WorkflowCostSummary::try_new(
                            15_535,
                            20_000,
                            35_535,
                            20_000 * u64::from(MAX_TOKEN_BUDGET),
                        )
                        .ok(),
                    )
                    .zip(
                        WorkflowCostSummary::try_new(
                            15_536,
                            20_000,
                            35_536,
                            20_000 * u64::from(MAX_TOKEN_BUDGET),
                        )
                        .ok(),
                    )
                    .map(
                        |(
                            ((((a65534, one_llm), two_mixed), left_30k), right_35535),
                            right_35536,
                        )| {
                            assert_eq!(
                                a65534.merge(one_llm).map(WorkflowCostSummary::into_parts),
                                Some((65_534, 1, u16::MAX, u64::from(MAX_TOKEN_BUDGET)))
                            );
                            assert_eq!(a65534.merge(two_mixed), None);
                            assert_eq!(
                                left_30k.merge(right_35535).map(WorkflowCostSummary::into_parts),
                                Some((
                                    25_535,
                                    40_000,
                                    u16::MAX,
                                    40_000 * u64::from(MAX_TOKEN_BUDGET)
                                ))
                            );
                            assert_eq!(left_30k.merge(right_35536), None);
                        },
                    );
                assert_eq!(checked, Some(()));
            }
        }

        mod summarize_actions {
            use super::*;

            #[test]
            fn summarizes_empty_mixed_and_rejects_oversized_slices() {
                let checked = sample_policy()
                    .zip(native_action("fmt", NativeOperation::FormatCheck))
                    .zip(llm_action("plan", CapabilityClass::Plan))
                    .map(|((policy, native), llm)| {
                        assert_eq!(
                            WorkflowCostSummary::summarize_actions(&policy, &[])
                                .map(WorkflowCostSummary::into_parts),
                            Some((0, 0, 0, 0))
                        );
                        let slice = vec![native.clone(), llm, native.clone()];
                        assert_eq!(
                            WorkflowCostSummary::summarize_actions(&policy, &slice)
                                .map(WorkflowCostSummary::into_parts),
                            Some((2, 1, 3, 64_000))
                        );
                        let oversized = vec![native; usize::from(u16::MAX) + 1];
                        assert_eq!(
                            WorkflowCostSummary::summarize_actions(&policy, &oversized),
                            None
                        );
                    });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn accepts_exact_u16_max_slice_and_rejects_u16_max_plus_one() {
                let checked = sample_policy()
                    .zip(native_action("fmt", NativeOperation::FormatCheck))
                    .zip(llm_action("plan", CapabilityClass::Plan))
                    .map(|((policy, native), llm)| {
                        let mut actions = vec![native; usize::from(u16::MAX) - 1];
                        actions.push(llm.clone());
                        assert_eq!(actions.len(), usize::from(u16::MAX));
                        assert_eq!(
                            WorkflowCostSummary::summarize_actions(&policy, &actions)
                                .map(WorkflowCostSummary::into_parts),
                            Some((u16::MAX - 1, 1, u16::MAX, 64_000))
                        );

                        actions.push(llm);
                        assert_eq!(actions.len(), usize::from(u16::MAX) + 1);
                        assert_eq!(WorkflowCostSummary::summarize_actions(&policy, &actions), None);
                    });
                assert_eq!(checked, Some(()));
            }
        }

        #[cfg(feature = "proptest")]
        mod proptest {
            use super::*;

            mod arbitrary {
                use super::*;

                #[expect(
                    clippy::module_inception,
                    reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
                )]
                mod arbitrary {
                    use super::*;

                    mod arbitrary_with {
                        use ::proptest::prelude::Arbitrary;
                        use ::proptest::strategy::{Strategy, ValueTree};
                        use ::proptest::test_runner::TestRunner;

                        use super::*;

                        #[test]
                        fn generates_zero_llm_and_positive_llm_summaries_deterministically() {
                            let strategy = <WorkflowCostSummary as Arbitrary>::arbitrary_with(());
                            let mut runner = TestRunner::deterministic();
                            let mut saw_zero_llm = false;
                            let mut saw_positive_llm = false;
                            for _ in 0..32 {
                                let generated = strategy.new_tree(&mut runner).map(|tree| {
                                    let (native, llm, total, budget) = tree.current().into_parts();
                                    assert_eq!(
                                        u32::from(native) + u32::from(llm),
                                        u32::from(total)
                                    );
                                    if llm == 0 {
                                        assert_eq!(budget, 0);
                                        saw_zero_llm = true;
                                    } else {
                                        assert!(budget >= u64::from(llm));
                                        assert!(
                                            budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET)
                                        );
                                        saw_positive_llm = true;
                                    }
                                });
                                assert_eq!(generated, Ok(()));
                            }
                            assert!(saw_zero_llm);
                            assert!(saw_positive_llm);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::borrow::ToOwned;
    use alloc::vec;
    use alloc::vec::Vec;

    use proptest::prelude::*;
    use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

    use super::{
        ActionExecutionPlan, CostSummaryError, ModelRoute, RoutingPolicy, WorkflowCostSummary,
    };
    use crate::action::{
        CapabilityClass, MAX_TOKEN_BUDGET, ModelName, NativeOperation, ProviderFamily, StepLabel,
        TokenBudget, WorkflowAction,
    };
    use crate::combinators::{composite_step, sequence};

    fn test_policy(budgets: [u32; 5]) -> Option<RoutingPolicy> {
        let make = |provider: ProviderFamily, name: &str, raw_budget: u32| -> Option<ModelRoute> {
            let model = ModelName::try_new(name.to_owned()).ok();
            let budget =
                core::num::NonZeroU32::new(raw_budget).and_then(|nz| TokenBudget::try_new(nz).ok());
            model.zip(budget).map(|(m, b)| ModelRoute::new(provider, m, b))
        };
        make(ProviderFamily::OpenAi, "gpt-5.4", budgets[0])
            .zip(make(ProviderFamily::CodexCli, "gpt-5.4-codex", budgets[1]))
            .zip(make(ProviderFamily::Gemini, "gemini-2.5-pro", budgets[2]))
            .zip(make(ProviderFamily::Anthropic, "claude-sonnet-4-6", budgets[3]))
            .zip(make(ProviderFamily::AntigravityCli, "gemini-2.5-flash", budgets[4]))
            .map(|((((plan, implement), review), fixup), summarize)| {
                RoutingPolicy::new(plan, implement, review, fixup, summarize)
            })
    }

    fn repeat_composite_prop(
        child: &WorkflowNet<WorkflowAction>,
        count: u16,
    ) -> Option<WorkflowNet<WorkflowAction>> {
        let places: Option<Vec<PlaceId>> =
            (1..=count + 1).map(|i| PlaceId::try_new(i).ok()).collect();
        places.and_then(|places| {
            let transitions: Option<Vec<Transition<WorkflowAction>>> = (1..=count)
                .map(|i| {
                    TransitionId::try_new(i).ok().and_then(|tid| {
                        let input = InputPort::dependency(places[usize::from(i - 1)], None);
                        let output = places[usize::from(i)];
                        Transition::try_composite(tid, vec![input], vec![output], child.clone())
                            .ok()
                    })
                })
                .collect();
            let entry = places[0];
            let exit = places[usize::from(count)];
            transitions
                .and_then(|trs| PetriNet::try_new(places, trs).ok())
                .and_then(|net| WorkflowNet::try_new(net, entry, exit, Vec::new()).ok())
        })
    }

    fn build_action_vec(kinds: Vec<(bool, usize, usize)>) -> Option<Vec<WorkflowAction>> {
        kinds
            .into_iter()
            .enumerate()
            .map(|(idx, (is_native, op_idx, cap_idx))| {
                StepLabel::try_new(alloc::format!("step-{idx}")).ok().map(|lbl| {
                    if is_native {
                        let op =
                            NativeOperation::members()[op_idx % NativeOperation::members().len()];
                        WorkflowAction::native(lbl, op)
                    } else {
                        let cap =
                            CapabilityClass::members()[cap_idx % CapabilityClass::members().len()];
                        WorkflowAction::llm(lbl, cap)
                    }
                })
            })
            .collect()
    }

    mod routing_policy {
        use super::*;

        proptest! {
            #[test]
            fn converting_llm_action_to_native_strictly_reduces_budget(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 1..=24),
            ) {
                let built_policy = test_policy(budgets);
                prop_assert!(built_policy.is_some());
                if let Some(policy) = built_policy {
                    let mut actions: Vec<WorkflowAction> = Vec::with_capacity(kinds.len());
                    for (idx, (is_native, op_idx, cap_idx)) in kinds.into_iter().enumerate() {
                        let label = StepLabel::try_new(alloc::format!("step-{idx}"));
                        prop_assert!(label.is_ok());
                        if let Ok(lbl) = label {
                            let action = if is_native {
                                let op = NativeOperation::members()[op_idx % NativeOperation::members().len()];
                                WorkflowAction::native(lbl, op)
                            } else {
                                let cap = CapabilityClass::members()[cap_idx % CapabilityClass::members().len()];
                                WorkflowAction::llm(lbl, cap)
                            };
                            actions.push(action);
                        }
                    }

                    let before = WorkflowCostSummary::summarize_actions(&policy, &actions);
                    prop_assert!(before.is_some());
                    if let Some(before) = before {
                        prop_assert_eq!(
                            u32::from(*before.native_transitions()) + u32::from(*before.llm_transitions()),
                            u32::from(*before.total_transitions())
                        );
                        if *before.llm_transitions() == 0 {
                            prop_assert_eq!(*before.max_llm_token_budget(), 0);
                        }
                        if let Some((llm_idx, llm_action)) =
                            actions.iter().enumerate().find(|(_, a)| a.is_llm())
                        {
                            let mut converted = actions.clone();
                            converted[llm_idx] = WorkflowAction::native(
                                llm_action.label().clone(),
                                NativeOperation::VerifyGate,
                            );
                            let after = WorkflowCostSummary::summarize_actions(&policy, &converted);
                            prop_assert!(after.is_some());
                            if let Some(after) = after {
                                prop_assert!(*after.max_llm_token_budget() < *before.max_llm_token_budget());
                                prop_assert_eq!(*after.native_transitions(), *before.native_transitions() + 1);
                                prop_assert_eq!(*after.llm_transitions() + 1, *before.llm_transitions());
                            }
                        }
                    }
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_routing_policy_resolves_every_capability_with_positive_budget(
                policy in any::<RoutingPolicy>(),
                action in any::<WorkflowAction>(),
            ) {
                let plan = policy.resolve_action(&action);
                if action.is_native() {
                    prop_assert_eq!(plan.token_cost_bound(), 0);
                } else {
                    prop_assert!(plan.token_cost_bound() >= 1);
                    prop_assert!(plan.token_cost_bound() <= MAX_TOKEN_BUDGET);
                }
            }
        }

        mod route_for {
            use super::*;

            proptest! {
                #[test]
                fn returns_matching_configured_route_for_every_capability(
                    budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let policy = test_policy(budgets);
                    prop_assert!(policy.is_some());
                    if let Some(policy) = policy {
                        let cap = CapabilityClass::members()[cap_idx];
                        let route = policy.route_for(cap);
                        let expected = match cap {
                            CapabilityClass::Plan => policy.plan(),
                            CapabilityClass::Implement => policy.implement(),
                            CapabilityClass::Review => policy.review(),
                            CapabilityClass::Fixup => policy.fixup(),
                            CapabilityClass::Summarize => policy.summarize(),
                        };
                        prop_assert_eq!(route, expected);
                    }
                }
            }
        }

        mod resolve_action {
            use super::*;

            proptest! {
                #[test]
                fn resolves_native_and_llm_actions_deterministically(
                    budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                    prop_assert!(built.is_some());
                    if let Some((policy, label)) = built {
                        if is_native {
                            let op = NativeOperation::members()[op_idx];
                            let action = WorkflowAction::native(label, op);
                            prop_assert_eq!(
                                policy.resolve_action(&action),
                                ActionExecutionPlan::Native { operation: op }
                            );
                        } else {
                            let cap = CapabilityClass::members()[cap_idx];
                            let action = WorkflowAction::llm(label, cap);
                            prop_assert_eq!(
                                policy.resolve_action(&action),
                                ActionExecutionPlan::Llm {
                                    capability: cap,
                                    route: policy.route_for(cap).clone(),
                                }
                            );
                        }
                    }
                }
            }
        }

        mod summarize_workflow {
            use super::*;

            proptest! {
                #[test]
                fn matches_flattened_summarize_actions_across_nested_composites(
                    budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                    prefix_kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 1..=6),
                    inner_kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 1..=6),
                    sibling_kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 1..=6),
                ) {
                    let built = test_policy(budgets)
                        .zip(build_action_vec(prefix_kinds))
                        .zip(build_action_vec(inner_kinds))
                        .zip(build_action_vec(sibling_kinds));
                    prop_assert!(built.is_some());
                    if let Some((((policy, prefix), inner_actions), sibling_actions)) = built {
                        let nested_child = sequence(inner_actions.clone())
                            .ok()
                            .and_then(|wf| composite_step(wf).ok());
                        let sibling_wf = sequence(sibling_actions.clone()).ok();
                        let combined = nested_child.zip(sibling_wf).and_then(|(nested, sibling)| {
                            let place_count = prefix.len() + 3;
                            let places = (1..=place_count)
                                .map(|idx| {
                                    u16::try_from(idx)
                                        .ok()
                                        .and_then(|n| PlaceId::try_new(n).ok())
                                })
                                .collect::<Option<Vec<_>>>();
                            places.and_then(|places| {
                                let atomic_trs = prefix
                                    .iter()
                                    .enumerate()
                                    .map(|(idx, action)| {
                                        u16::try_from(idx + 1)
                                            .ok()
                                            .and_then(|n| TransitionId::try_new(n).ok())
                                            .and_then(|tid| {
                                                Transition::try_atomic(
                                                    tid,
                                                    vec![InputPort::dependency(places[idx], None)],
                                                    vec![places[idx + 1]],
                                                    action.clone(),
                                                )
                                                .ok()
                                            })
                                    })
                                    .collect::<Option<Vec<_>>>();
                                let nested_tr = u16::try_from(prefix.len() + 1)
                                    .ok()
                                    .and_then(|n| TransitionId::try_new(n).ok())
                                    .and_then(|tid| {
                                        Transition::try_composite(
                                            tid,
                                            vec![InputPort::dependency(places[prefix.len()], None)],
                                            vec![places[prefix.len() + 1]],
                                            nested,
                                        )
                                        .ok()
                                    });
                                let sibling_tr = u16::try_from(prefix.len() + 2)
                                    .ok()
                                    .and_then(|n| TransitionId::try_new(n).ok())
                                    .and_then(|tid| {
                                        Transition::try_composite(
                                            tid,
                                            vec![InputPort::dependency(
                                                places[prefix.len() + 1],
                                                None,
                                            )],
                                            vec![places[prefix.len() + 2]],
                                            sibling,
                                        )
                                        .ok()
                                    });
                                atomic_trs.zip(nested_tr).zip(sibling_tr).and_then(
                                    |((mut transitions, nested_tr), sibling_tr)| {
                                        transitions.push(nested_tr);
                                        transitions.push(sibling_tr);
                                        let start = places[0];
                                        let end = places[place_count - 1];
                                        PetriNet::try_new(places, transitions).ok().and_then(|net| {
                                            WorkflowNet::try_new(net, start, end, Vec::new()).ok()
                                        })
                                    },
                                )
                            })
                        });
                        prop_assert!(combined.is_some());
                        if let Some(wf) = combined {
                            let mut flattened = prefix;
                            flattened.extend(inner_actions);
                            flattened.extend(sibling_actions);
                            let expected = WorkflowCostSummary::summarize_actions(&policy, &flattened);
                            prop_assert_eq!(policy.summarize_workflow(&wf).ok(), expected);
                        }
                    }
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn rejects_merge_nested_and_atomic_overflow_above_u16_max(
                    budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                    op_idx in 0usize..NativeOperation::members().len(),
                ) {
                    let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                    prop_assert!(built.is_some());
                    if let Some((policy, label)) = built {
                        let step = WorkflowAction::native(label, NativeOperation::members()[op_idx]);
                        let leaf_255 = sequence(vec![step.clone(); 255]).ok();
                        let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite_prop(wf, 255));
                        let merge_overflow =
                            mid_255.as_ref().and_then(|wf| repeat_composite_prop(wf, 2));
                        prop_assert_eq!(
                            merge_overflow.as_ref().map(|wf| policy.summarize_workflow(wf)),
                            Some(Err(CostSummaryError::TransitionCountOverflow))
                        );

                        let nested_err = merge_overflow.and_then(|wf| composite_step(wf).ok());
                        prop_assert_eq!(
                            nested_err.as_ref().map(|wf| policy.summarize_workflow(wf)),
                            Some(Err(CostSummaryError::TransitionCountOverflow))
                        );

                        let atomic_overflow =
                            mid_255.zip(leaf_255).and_then(|(block_65025, block_255)| {
                                let p1 = PlaceId::const_new::<1>();
                                let p2 = PlaceId::const_new::<2>();
                                let p3 = PlaceId::const_new::<3>();
                                let p4 = PlaceId::const_new::<4>();
                                let p5 = PlaceId::const_new::<5>();
                                let t1 = Transition::try_composite(
                                    TransitionId::const_new::<1>(),
                                    vec![InputPort::dependency(p1, None)],
                                    vec![p2],
                                    block_65025,
                                )
                                .ok();
                                let t2 = Transition::try_composite(
                                    TransitionId::const_new::<2>(),
                                    vec![InputPort::dependency(p2, None)],
                                    vec![p3],
                                    block_255.clone(),
                                )
                                .ok();
                                let t3 = Transition::try_composite(
                                    TransitionId::const_new::<3>(),
                                    vec![InputPort::dependency(p3, None)],
                                    vec![p4],
                                    block_255,
                                )
                                .ok();
                                let t4 = Transition::try_atomic(
                                    TransitionId::const_new::<4>(),
                                    vec![InputPort::dependency(p4, None)],
                                    vec![p5],
                                    step,
                                )
                                .ok();
                                t1.zip(t2)
                                    .zip(t3)
                                    .zip(t4)
                                    .and_then(|(((tr1, tr2), tr3), tr4)| {
                                        PetriNet::try_new(
                                            vec![p1, p2, p3, p4, p5],
                                            vec![tr1, tr2, tr3, tr4],
                                        )
                                        .ok()
                                    })
                                    .and_then(|net| {
                                        WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
                                    })
                            });
                        prop_assert_eq!(
                            atomic_overflow.as_ref().map(|wf| policy.summarize_workflow(wf)),
                            Some(Err(CostSummaryError::TransitionCountOverflow))
                        );
                    }
                }

                #[test]
                fn stops_projection_at_u16_max_plus_one_for_oversized_composite_trees(
                    budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                    op_idx in 0usize..NativeOperation::members().len(),
                    outer_count in 2u16..=16u16,
                ) {
                    fn count_projected_atomic(nodes: &[crate::routing::ActionTreeNode]) -> usize {
                        nodes
                            .iter()
                            .map(|node| match node {
                                crate::routing::ActionTreeNode::Atomic(_) => 1,
                                crate::routing::ActionTreeNode::Composite(children) => {
                                    count_projected_atomic(children)
                                }
                            })
                            .sum()
                    }

                    let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                    prop_assert!(built.is_some());
                    if let Some((policy, label)) = built {
                        let step = WorkflowAction::native(label, NativeOperation::members()[op_idx]);
                        let leaf_255 = sequence(vec![step; 255]).ok();
                        let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite_prop(wf, 255));
                        let huge =
                            mid_255.as_ref().and_then(|wf| repeat_composite_prop(wf, outer_count));
                        prop_assert_eq!(
                            huge.as_ref().map(|wf| {
                                let mut observed = 0usize;
                                let nodes =
                                    crate::routing::project_action_nodes_bounded(wf, &mut observed);
                                (observed, count_projected_atomic(&nodes))
                            }),
                            Some((65_536usize, 65_536usize))
                        );
                        prop_assert_eq!(
                            huge.as_ref().map(|wf| policy.summarize_workflow(wf)),
                            Some(Err(CostSummaryError::TransitionCountOverflow))
                        );

                        // Exact 65_535 atomic actions (255 * 255 + 255 + 255) projects and summarizes cleanly.
                        let exact_max = mid_255.zip(leaf_255).and_then(|(b65025, b255)| {
                            let p1 = PlaceId::const_new::<1>();
                            let p2 = PlaceId::const_new::<2>();
                            let p3 = PlaceId::const_new::<3>();
                            let p4 = PlaceId::const_new::<4>();
                            let t1 = Transition::try_composite(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                b65025,
                            )
                            .ok();
                            let t2 = Transition::try_composite(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                b255.clone(),
                            )
                            .ok();
                            let t3 = Transition::try_composite(
                                TransitionId::const_new::<3>(),
                                vec![InputPort::dependency(p3, None)],
                                vec![p4],
                                b255,
                            )
                            .ok();
                            t1.zip(t2)
                                .zip(t3)
                                .and_then(|((tr1, tr2), tr3)| {
                                    PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr1, tr2, tr3])
                                        .ok()
                                })
                                .and_then(|net| WorkflowNet::try_new(net, p1, p4, Vec::new()).ok())
                        });
                        prop_assert_eq!(
                            exact_max.as_ref().map(|wf| {
                                let mut observed = 0usize;
                                let nodes =
                                    crate::routing::project_action_nodes_bounded(wf, &mut observed);
                                (observed, count_projected_atomic(&nodes))
                            }),
                            Some((65_535usize, 65_535usize))
                        );
                        prop_assert_eq!(
                            exact_max
                                .as_ref()
                                .and_then(|wf| policy.summarize_workflow(wf).ok())
                                .map(WorkflowCostSummary::into_parts),
                            Some((65_535, 0, 65_535, 0))
                        );
                    }
                }
            }
        }
    }

    mod action_execution_plan {
        use super::*;

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_execution_plan_obeys_token_bounds(plan in any::<ActionExecutionPlan>()) {
                match plan {
                    ActionExecutionPlan::Native { .. } => prop_assert_eq!(plan.token_cost_bound(), 0),
                    ActionExecutionPlan::Llm { .. } => {
                        prop_assert!(plan.token_cost_bound() >= 1);
                        prop_assert!(plan.token_cost_bound() <= MAX_TOKEN_BUDGET);
                    }
                }
            }
        }

        mod token_cost_bound {
            use super::*;

            proptest! {
                #[test]
                fn returns_zero_for_native_and_exact_budget_for_llm(
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                    raw_budget in 1u32..=MAX_TOKEN_BUDGET,
                ) {
                    if is_native {
                        let plan = ActionExecutionPlan::Native {
                            operation: NativeOperation::members()[op_idx],
                        };
                        prop_assert_eq!(plan.token_cost_bound(), 0);
                    } else {
                        let route = ModelName::try_new("gpt-5.4".to_owned())
                            .ok()
                            .zip(
                                core::num::NonZeroU32::new(raw_budget)
                                    .and_then(|nz| TokenBudget::try_new(nz).ok()),
                            )
                            .map(|(m, b)| ModelRoute::new(ProviderFamily::OpenAi, m, b));
                        prop_assert!(route.is_some());
                        if let Some(route) = route {
                            let plan = ActionExecutionPlan::Llm {
                                capability: CapabilityClass::members()[cap_idx],
                                route,
                            };
                            prop_assert_eq!(plan.token_cost_bound(), raw_budget);
                        }
                    }
                }
            }
        }

        #[cfg(feature = "serde")]
        mod serde {
            use super::*;

            mod serialize {
                use super::*;
                use crate::compact_codec::{BinToken, encode_tokens};

                proptest! {
                    #[test]
                    fn emits_expected_json_and_compact_tokens_across_variants(
                        is_native in any::<bool>(),
                        op_idx in 0usize..NativeOperation::members().len(),
                        cap_idx in 0usize..CapabilityClass::members().len(),
                        prov_idx in 0usize..ProviderFamily::members().len(),
                        raw_model in "[a-zA-Z0-9._:/-]{1,128}",
                        raw_budget in 1u32..=MAX_TOKEN_BUDGET,
                    ) {
                        if is_native {
                            let op = NativeOperation::members()[op_idx];
                            let plan = ActionExecutionPlan::Native { operation: op };
                            prop_assert_eq!(
                                serde_json::to_string(&plan).ok(),
                                Some(alloc::format!(
                                    r#"{{"kind":"native","operation":"{}"}}"#,
                                    op.as_str()
                                ))
                            );
                            prop_assert_eq!(
                                encode_tokens(&plan, false, None),
                                Ok(vec![BinToken::U32(0), BinToken::Str(op.as_str().to_owned())])
                            );
                            for fail_step in 0..=4 {
                                prop_assert!(encode_tokens(&plan, true, Some(fail_step)).is_err());
                            }
                            prop_assert!(encode_tokens(&plan, false, Some(0)).is_err());
                        } else {
                            let cap = CapabilityClass::members()[cap_idx];
                            let prov = ProviderFamily::members()[prov_idx];
                            let route = ModelName::try_new(raw_model)
                                .ok()
                                .zip(
                                    core::num::NonZeroU32::new(raw_budget)
                                        .and_then(|nz| TokenBudget::try_new(nz).ok()),
                                )
                                .map(|(m, b)| ModelRoute::new(prov, m, b));
                            prop_assert!(route.is_some());
                            if let Some(route) = route {
                                let model_str = route.model().as_str().to_owned();
                                let plan = ActionExecutionPlan::Llm { capability: cap, route };
                                prop_assert_eq!(
                                    serde_json::to_string(&plan).ok(),
                                    Some(alloc::format!(
                                        r#"{{"kind":"llm","capability":"{}","route":{{"provider":"{}","model":"{model_str}","token_budget":{raw_budget}}}}}"#,
                                        cap.as_str(),
                                        prov.as_str(),
                                    ))
                                );
                                prop_assert_eq!(
                                    encode_tokens(&plan, false, None),
                                    Ok(vec![
                                        BinToken::U32(1),
                                        BinToken::Str(cap.as_str().to_owned()),
                                        BinToken::Str(prov.as_str().to_owned()),
                                        BinToken::Str(model_str),
                                        BinToken::U32(raw_budget),
                                    ])
                                );
                                for fail_step in 0..=6 {
                                    prop_assert!(
                                        encode_tokens(&plan, true, Some(fail_step)).is_err()
                                    );
                                }
                                for fail_step in 0..=2 {
                                    prop_assert!(
                                        encode_tokens(&plan, false, Some(fail_step)).is_err()
                                    );
                                }
                            }
                        }
                    }
                }
            }
            mod deserialize {
                use alloc::string::ToString;

                use super::*;
                use crate::compact_codec::{
                    BinToken, decode_tokens, decode_tokens_with_mode, encode_tokens,
                };

                proptest! {
                    #[test]
                    fn round_trips_json_and_compact_and_rejects_invalid_discriminators(
                        is_native in any::<bool>(),
                        op_idx in 0usize..NativeOperation::members().len(),
                        cap_idx in 0usize..CapabilityClass::members().len(),
                        prov_idx in 0usize..ProviderFamily::members().len(),
                        raw_budget in 1u32..=MAX_TOKEN_BUDGET,
                        bad_variant in 2u32..=100u32,
                    ) {
                        if is_native {
                            let op = NativeOperation::members()[op_idx];
                            let plan = ActionExecutionPlan::Native { operation: op };
                            let json = serde_json::to_string(&plan).ok();
                            prop_assert_eq!(
                                json.and_then(|raw| serde_json::from_str::<ActionExecutionPlan>(&raw).ok()),
                                Some(plan.clone())
                            );
                            let tokens = encode_tokens(&plan, false, None).ok();
                            prop_assert_eq!(
                                tokens.and_then(|t| decode_tokens::<ActionExecutionPlan>(t).ok()),
                                Some(plan.clone())
                            );
                            prop_assert_eq!(
                                decode_tokens::<ActionExecutionPlan>(vec![
                                    BinToken::Str("native".to_owned()),
                                    BinToken::Str(op.as_str().to_owned()),
                                ]),
                                Ok(plan)
                            );
                            prop_assert!(
                                decode_tokens::<ActionExecutionPlan>(vec![
                                    BinToken::U32(bad_variant),
                                    BinToken::Str(op.as_str().to_owned()),
                                ])
                                .is_err()
                            );
                            let bad_json = alloc::format!(
                                r#"{{"kind":0,"operation":"{}"}}"#,
                                op.as_str()
                            );
                            prop_assert!(serde_json::from_str::<ActionExecutionPlan>(&bad_json).is_err());
                        } else {
                            let cap = CapabilityClass::members()[cap_idx];
                            let prov = ProviderFamily::members()[prov_idx];
                            let route = ModelName::try_new("gpt-5.4".to_owned())
                                .ok()
                                .zip(
                                    core::num::NonZeroU32::new(raw_budget)
                                        .and_then(|nz| TokenBudget::try_new(nz).ok()),
                                )
                                .map(|(m, b)| ModelRoute::new(prov, m, b));
                            prop_assert!(route.is_some());
                            if let Some(route) = route {
                                let plan = ActionExecutionPlan::Llm { capability: cap, route };
                                let json = serde_json::to_string(&plan).ok();
                                prop_assert_eq!(
                                    json.and_then(|raw| serde_json::from_str::<ActionExecutionPlan>(&raw).ok()),
                                    Some(plan.clone())
                                );
                                let tokens = encode_tokens(&plan, false, None).ok();
                                prop_assert_eq!(
                                    tokens.and_then(|t| decode_tokens::<ActionExecutionPlan>(t).ok()),
                                    Some(plan.clone())
                                );
                                prop_assert_eq!(
                                    decode_tokens::<ActionExecutionPlan>(vec![
                                        BinToken::Str("llm".to_owned()),
                                        BinToken::Str(cap.as_str().to_owned()),
                                        BinToken::Str(prov.as_str().to_owned()),
                                        BinToken::Str("gpt-5.4".to_owned()),
                                        BinToken::U32(raw_budget),
                                    ]),
                                    Ok(plan)
                                );
                                prop_assert!(
                                    decode_tokens::<ActionExecutionPlan>(vec![
                                        BinToken::U32(bad_variant),
                                        BinToken::Str(cap.as_str().to_owned()),
                                        BinToken::Str(prov.as_str().to_owned()),
                                        BinToken::Str("gpt-5.4".to_owned()),
                                        BinToken::U32(raw_budget),
                                    ])
                                    .is_err()
                                );
                                let bad_json = alloc::format!(
                                    r#"{{"kind":1,"capability":"{}","route":{{"provider":"{}","model":"gpt-5.4","token_budget":{raw_budget}}}}}"#,
                                    cap.as_str(),
                                    prov.as_str()
                                );
                                prop_assert!(
                                    serde_json::from_str::<ActionExecutionPlan>(&bad_json).is_err()
                                );
                            }
                        }
                        prop_assert!(
                            decode_tokens::<ActionExecutionPlan>(vec![BinToken::NotEnum]).is_err()
                        );
                        prop_assert!(
                            decode_tokens_with_mode::<ActionExecutionPlan>(
                                vec![BinToken::U32(0)],
                                true,
                            )
                            .is_err()
                        );
                    }

                    #[test]
                    fn rejects_malformed_json_and_compact_payloads(
                        op_idx in 0usize..NativeOperation::members().len(),
                        op2_idx in 0usize..NativeOperation::members().len(),
                        cap_idx in 0usize..CapabilityClass::members().len(),
                        cap2_idx in 0usize..CapabilityClass::members().len(),
                        prov_idx in 0usize..ProviderFamily::members().len(),
                        raw_model in "[a-zA-Z0-9._:/-]{1,128}",
                        raw_budget in 1u32..=MAX_TOKEN_BUDGET,
                        extra_suffix in "[a-z0-9_]{0,60}",
                        oversized_len in 65usize..=128usize,
                    ) {
                        let op = NativeOperation::members()[op_idx].as_str();
                        let op2 = NativeOperation::members()[op2_idx].as_str();
                        let cap = CapabilityClass::members()[cap_idx].as_str();
                        let cap2 = CapabilityClass::members()[cap2_idx].as_str();
                        let prov = ProviderFamily::members()[prov_idx].as_str();
                        let route_json = alloc::format!(
                            r#"{{"provider":"{prov}","model":"{raw_model}","token_budget":{raw_budget}}}"#
                        );
                        let short_unknown = alloc::format!("x_{extra_suffix}");
                        let exact_boundary = alloc::format!("x_{}", "a".repeat(62));
                        let oversized_unknown = "z".repeat(oversized_len);

                        // Duplicate JSON fields.
                        let dup_kind = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"native","kind":"llm","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(dup_kind.as_deref().is_some_and(|m| m.contains("duplicate field")));
                        prop_assert!(dup_kind.as_deref().is_some_and(|m| m.contains("kind")));

                        let dup_op = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"native","operation":"{op}","operation":"{op2}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(dup_op.as_deref().is_some_and(|m| m.contains("duplicate field")));
                        prop_assert!(dup_op.as_deref().is_some_and(|m| m.contains("operation")));

                        let dup_cap = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"llm","capability":"{cap}","capability":"{cap2}","route":{route_json}}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(dup_cap.as_deref().is_some_and(|m| m.contains("duplicate field")));
                        prop_assert!(dup_cap.as_deref().is_some_and(|m| m.contains("capability")));

                        let dup_route = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"llm","capability":"{cap}","route":{route_json},"route":{route_json}}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(dup_route.as_deref().is_some_and(|m| m.contains("duplicate field")));
                        prop_assert!(dup_route.as_deref().is_some_and(|m| m.contains("route")));

                        // Missing required JSON fields.
                        let missing_kind = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(missing_kind.as_deref().is_some_and(|m| m.contains("missing field")));
                        prop_assert!(missing_kind.as_deref().is_some_and(|m| m.contains("kind")));

                        let missing_op = serde_json::from_str::<ActionExecutionPlan>(r#"{"kind":"native"}"#)
                            .err()
                            .map(|e| e.to_string());
                        prop_assert!(missing_op.as_deref().is_some_and(|m| m.contains("missing field")));
                        prop_assert!(missing_op.as_deref().is_some_and(|m| m.contains("operation")));

                        let missing_cap = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"llm","route":{route_json}}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(missing_cap.as_deref().is_some_and(|m| m.contains("missing field")));
                        prop_assert!(missing_cap.as_deref().is_some_and(|m| m.contains("capability")));

                        let missing_route = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"llm","capability":"{cap}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(missing_route.as_deref().is_some_and(|m| m.contains("missing field")));
                        prop_assert!(missing_route.as_deref().is_some_and(|m| m.contains("route")));

                        // Unknown and cross-variant JSON fields.
                        let unknown_short = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"native","operation":"{op}","{short_unknown}":true}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(unknown_short.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(unknown_short.as_deref().is_some_and(|m| m.contains(&short_unknown)));

                        let unknown_boundary = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"native","operation":"{op}","{exact_boundary}":true}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(unknown_boundary.as_deref().is_some_and(|m| m.contains(&exact_boundary)));
                        prop_assert!(unknown_boundary.as_deref().is_some_and(|m| !m.contains("<oversized>")));

                        let unknown_oversized = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"native","operation":"{op}","{oversized_unknown}":true}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(unknown_oversized.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(unknown_oversized.as_deref().is_some_and(|m| m.contains("<oversized>")));

                        let native_with_cap = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"native","operation":"{op}","capability":"{cap}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(native_with_cap.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(native_with_cap.as_deref().is_some_and(|m| m.contains("capability")));

                        let native_with_route = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"native","operation":"{op}","route":{route_json}}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(native_with_route.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(native_with_route.as_deref().is_some_and(|m| m.contains("route")));

                        let llm_with_op = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"llm","capability":"{cap}","route":{route_json},"operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(llm_with_op.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(llm_with_op.as_deref().is_some_and(|m| m.contains("operation")));

                        // Unknown kinds, invalid inner values, non-map JSON, and non-string keys.
                        let bad_kind_short = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"{short_unknown}","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(bad_kind_short.as_deref().is_some_and(|m| m.contains(&short_unknown)));

                        let bad_kind_oversized = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                            r#"{{"kind":"{oversized_unknown}","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(bad_kind_oversized.as_deref().is_some_and(|m| m.contains("<oversized>")));

                        let bad_op_json = r#"{"kind":"native","operation":"bogus"}"#;
                        prop_assert!(
                            serde_json::from_str::<ActionExecutionPlan>(bad_op_json).is_err()
                        );
                        let bad_cap_json = alloc::format!(
                            r#"{{"kind":"llm","capability":"bogus","route":{route_json}}}"#
                        );
                        prop_assert!(
                            serde_json::from_str::<ActionExecutionPlan>(&bad_cap_json).is_err()
                        );
                        let bad_route_json = alloc::format!(
                            r#"{{"kind":"llm","capability":"{cap}","route":123}}"#
                        );
                        prop_assert!(
                            serde_json::from_str::<ActionExecutionPlan>(&bad_route_json).is_err()
                        );
                        prop_assert!(serde_json::from_str::<ActionExecutionPlan>("123").is_err());

                        let non_string_key =
                            ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                                core::iter::once((1u32, 2u32)),
                            );
                        let key_err =
                            <ActionExecutionPlan as ::serde::Deserialize>::deserialize(non_string_key)
                                .err()
                                .map(|e| e.to_string());
                        prop_assert!(
                            key_err.as_deref().is_some_and(|m| m.contains("ActionExecutionPlan field"))
                        );

                        // Compact-mode malformed variant and payload rejection branches.
                        prop_assert!(
                            decode_tokens::<ActionExecutionPlan>(vec![
                                BinToken::U16(0),
                                BinToken::Str(op.to_owned()),
                            ])
                            .is_err()
                        );
                        prop_assert!(
                            decode_tokens::<ActionExecutionPlan>(vec![
                                BinToken::Str(short_unknown),
                                BinToken::Str(op.to_owned()),
                            ])
                            .is_err()
                        );
                        let compact_oversized = decode_tokens::<ActionExecutionPlan>(vec![
                            BinToken::Str(oversized_unknown),
                            BinToken::Str(op.to_owned()),
                        ])
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(
                            compact_oversized.as_deref().is_some_and(|m| m.contains("<oversized>"))
                        );
                        prop_assert!(
                            decode_tokens::<ActionExecutionPlan>(vec![
                                BinToken::U32(0),
                                BinToken::Str("bogus".to_owned()),
                            ])
                            .is_err()
                        );
                        prop_assert!(
                            decode_tokens::<ActionExecutionPlan>(vec![
                                BinToken::U32(1),
                                BinToken::Str("bogus".to_owned()),
                                BinToken::Str(prov.to_owned()),
                                BinToken::Str(raw_model),
                                BinToken::U32(raw_budget),
                            ])
                            .is_err()
                        );
                    }
                }
            }
        }

        #[cfg(feature = "proptest")]
        mod proptest {
            use super::*;

            mod arbitrary {
                use super::*;

                #[expect(
                    clippy::module_inception,
                    reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
                )]
                mod arbitrary {
                    use super::*;

                    mod arbitrary_with {
                        use super::*;

                        proptest! {
                            #![proptest_config(ProptestConfig {
                                max_local_rejects: 0,
                                ..ProptestConfig::default()
                            })]

                            #[test]
                            fn generates_valid_native_and_llm_plans_without_rejections(
                                plan in <ActionExecutionPlan as Arbitrary>::arbitrary_with(()),
                            ) {
                                match plan {
                                    ActionExecutionPlan::Native { .. } => {
                                        prop_assert_eq!(plan.token_cost_bound(), 0);
                                    }
                                    ActionExecutionPlan::Llm { .. } => {
                                        prop_assert!(plan.token_cost_bound() >= 1);
                                        prop_assert!(plan.token_cost_bound() <= MAX_TOKEN_BUDGET);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    mod workflow_cost_summary {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_count_and_budget_invariants(
                native in 0u16..=100u16,
                llm in 0u16..=100u16,
                total in 0u16..=200u16,
                budget in 0u64..=5_000_000u64,
            ) {
                let count_ok = u32::from(native) + u32::from(llm) == u32::from(total);
                let budget_ok = if llm == 0 {
                    budget == 0
                } else {
                    budget >= u64::from(llm) && budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET)
                };
                prop_assert_eq!(
                    WorkflowCostSummary::try_new(native, llm, total, budget).is_ok(),
                    count_ok && budget_ok
                );
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 512,
                max_local_rejects: 0,
                ..ProptestConfig::default()
            })]

            #[test]
            fn arbitrary_generates_valid_summaries_without_rejections(
                summary in any::<WorkflowCostSummary>(),
            ) {
                let native = *summary.native_transitions();
                let llm = *summary.llm_transitions();
                let total = *summary.total_transitions();
                let budget = *summary.max_llm_token_budget();
                prop_assert_eq!(u32::from(native) + u32::from(llm), u32::from(total));
                if llm == 0 {
                    prop_assert_eq!(budget, 0);
                } else {
                    prop_assert!(budget >= u64::from(llm));
                    prop_assert!(budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET));
                }
            }
        }

        #[cfg(feature = "proptest")]
        mod proptest {
            use super::*;

            mod arbitrary {
                use super::*;

                #[expect(
                    clippy::module_inception,
                    reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
                )]
                mod arbitrary {
                    use super::*;

                    mod arbitrary_with {
                        use super::*;

                        proptest! {
                            #![proptest_config(ProptestConfig {
                                cases: 512,
                                max_local_rejects: 0,
                                ..ProptestConfig::default()
                            })]

                            #[test]
                            fn generates_valid_summaries_with_zero_local_rejects(
                                summary in <WorkflowCostSummary as Arbitrary>::arbitrary_with(()),
                            ) {
                                let (native, llm, total, budget) = summary.into_parts();
                                prop_assert_eq!(u32::from(native) + u32::from(llm), u32::from(total));
                                if llm == 0 {
                                    prop_assert_eq!(budget, 0);
                                } else {
                                    prop_assert!(budget >= u64::from(llm));
                                    prop_assert!(budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET));
                                }
                            }
                        }
                    }
                }
            }
        }

        mod zero {
            use super::*;

            proptest! {
                #[test]
                fn acts_as_merge_identity_with_all_zero_fields(
                    native in 0u16..=1_000u16,
                    llm in 0u16..=1_000u16,
                    per_llm in 1u32..=MAX_TOKEN_BUDGET,
                ) {
                    let z = WorkflowCostSummary::zero();
                    prop_assert_eq!(z.into_parts(), (0, 0, 0, 0));
                    let total = native + llm;
                    let budget = u64::from(llm) * u64::from(per_llm);
                    let summary = WorkflowCostSummary::try_new(native, llm, total, budget).ok();
                    prop_assert!(summary.is_some());
                    if let Some(summary) = summary {
                        prop_assert_eq!(z.merge(summary), Some(summary));
                        prop_assert_eq!(summary.merge(z), Some(summary));
                    }
                }
            }
        }

        mod record_action {
            use super::*;

            proptest! {
                #[test]
                fn updates_counts_and_budget_or_returns_none_at_u16_max(
                    budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                    native in 0u16..=1_000u16,
                    llm in 0u16..=1_000u16,
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                    prop_assert!(built.is_some());
                    if let Some((policy, label)) = built {
                        let base_budget = u64::from(llm) * u64::from(budgets[0]);
                        let base = WorkflowCostSummary::try_new(native, llm, native + llm, base_budget).ok();
                        let max_summary = WorkflowCostSummary::try_new(u16::MAX, 0, u16::MAX, 0).ok();
                        prop_assert!(base.is_some());
                        prop_assert!(max_summary.is_some());
                        if let (Some(base), Some(max_summary)) = (base, max_summary) {
                            if is_native {
                                let action =
                                    WorkflowAction::native(label, NativeOperation::members()[op_idx]);
                                prop_assert_eq!(
                                    base.record_action(&policy, &action)
                                        .map(WorkflowCostSummary::into_parts),
                                    Some((native + 1, llm, native + llm + 1, base_budget))
                                );
                                prop_assert_eq!(max_summary.record_action(&policy, &action), None);
                            } else {
                                let cap = CapabilityClass::members()[cap_idx];
                                let action = WorkflowAction::llm(label, cap);
                                let step_budget = u64::from(policy.route_for(cap).token_budget().as_u32());
                                prop_assert_eq!(
                                    base.record_action(&policy, &action)
                                        .map(WorkflowCostSummary::into_parts),
                                    Some((native, llm + 1, native + llm + 1, base_budget + step_budget))
                                );
                                prop_assert_eq!(max_summary.record_action(&policy, &action), None);
                            }
                        }
                    }
                }
            }
        }

        mod merge {
            use super::*;

            proptest! {
                #[test]
                fn adds_fields_within_u16_max_and_rejects_overflow(
                    t1 in 0u16..=u16::MAX,
                    t2 in 0u16..=u16::MAX,
                    llm1_raw in 0u16..=u16::MAX,
                    llm2_raw in 0u16..=u16::MAX,
                ) {
                    let l1 = llm1_raw.min(t1);
                    let l2 = llm2_raw.min(t2);
                    let n1 = t1 - l1;
                    let n2 = t2 - l2;
                    let b1 = u64::from(l1) * 100;
                    let b2 = u64::from(l2) * 200;
                    let pair = WorkflowCostSummary::try_new(n1, l1, t1, b1)
                        .ok()
                        .zip(WorkflowCostSummary::try_new(n2, l2, t2, b2).ok());
                    prop_assert!(pair.is_some());
                    if let Some((a, b)) = pair {
                        let sum = a.merge(b);
                        if u32::from(t1) + u32::from(t2) > u32::from(u16::MAX) {
                            prop_assert_eq!(sum, None);
                        } else {
                            prop_assert_eq!(
                                sum.map(WorkflowCostSummary::into_parts),
                                Some((n1 + n2, l1 + l2, t1 + t2, b1 + b2))
                            );
                        }
                    }
                }

                #[test]
                fn accepts_exact_u16_max_and_rejects_u16_max_plus_one(
                    t1 in 1u16..=u16::MAX,
                    l1_raw in 0u16..=u16::MAX,
                    l2_raw in 0u16..=u16::MAX,
                    per_llm in 1u32..=MAX_TOKEN_BUDGET,
                ) {
                    let t2_exact = u16::MAX - t1;
                    let t2_over = t2_exact + 1;
                    let l1 = l1_raw.min(t1);
                    let n1 = t1 - l1;
                    let l2 = l2_raw.min(t2_exact);
                    let n2 = t2_exact - l2;
                    let b1 = u64::from(l1) * u64::from(per_llm);
                    let b2 = u64::from(l2) * u64::from(per_llm);
                    let built = WorkflowCostSummary::try_new(n1, l1, t1, b1)
                        .ok()
                        .zip(WorkflowCostSummary::try_new(n2, l2, t2_exact, b2).ok())
                        .zip(WorkflowCostSummary::try_new(n2 + 1, l2, t2_over, b2).ok());
                    prop_assert!(built.is_some());
                    if let Some(((a, b_exact), b_over)) = built {
                        prop_assert_eq!(
                            a.merge(b_exact).map(WorkflowCostSummary::into_parts),
                            Some((n1 + n2, l1 + l2, u16::MAX, b1 + b2))
                        );
                        prop_assert_eq!(a.merge(b_over), None);
                    }
                }
            }
        }

        mod summarize_actions {
            use super::*;

            proptest! {
                #[test]
                fn matches_sequential_record_action_folding(
                    budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                    kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 0..=24),
                ) {
                    let built = test_policy(budgets).zip(build_action_vec(kinds));
                    prop_assert!(built.is_some());
                    if let Some((policy, actions)) = built {
                        let folded = actions.iter().try_fold(
                            WorkflowCostSummary::zero(),
                            |acc, action| acc.record_action(&policy, action),
                        );
                        prop_assert_eq!(
                            WorkflowCostSummary::summarize_actions(&policy, &actions),
                            folded
                        );
                    }
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn accepts_exact_u16_max_and_rejects_u16_max_plus_one(
                    budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                    prop_assert!(built.is_some());
                    if let Some((policy, label)) = built {
                        let native =
                            WorkflowAction::native(label.clone(), NativeOperation::members()[op_idx]);
                        let cap = CapabilityClass::members()[cap_idx];
                        let llm = WorkflowAction::llm(label, cap);
                        let step_budget = u64::from(policy.route_for(cap).token_budget().as_u32());

                        let mut actions = vec![native; usize::from(u16::MAX) - 1];
                        actions.push(llm.clone());
                        prop_assert_eq!(actions.len(), usize::from(u16::MAX));
                        prop_assert_eq!(
                            WorkflowCostSummary::summarize_actions(&policy, &actions)
                                .map(WorkflowCostSummary::into_parts),
                            Some((u16::MAX - 1, 1, u16::MAX, step_budget))
                        );

                        actions.push(llm);
                        prop_assert_eq!(actions.len(), usize::from(u16::MAX) + 1);
                        prop_assert_eq!(
                            WorkflowCostSummary::summarize_actions(&policy, &actions),
                            None
                        );
                    }
                }
            }
        }
    }
}
