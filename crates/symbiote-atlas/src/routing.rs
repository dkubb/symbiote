//! Deterministic per-capability [`RoutingPolicy`] and Verus-verified [`WorkflowCostSummary`] accounting.

use alloc::vec::Vec;
#[cfg(feature = "serde")]
use core::fmt;

use symbiote_petri::{TransitionBody, WorkflowNet};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, nat, old, seq};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum CostSummaryError {
    /// Total atomic `Transition` count across nested scopes exceeded `u16::MAX` (`65_535`).
    #[error("workflow atomic transition count exceeds WorkflowCostSummary u16 limit")]
    TransitionCountOverflow,
}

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

    /// Prove that converting any `WorkflowAction` at `idx` to a [`crate::action::NativeTransition`]
    /// preserves or strictly reduces `spec_actions_budget`.
    ///
    /// When `actions[idx]` is [`WorkflowAction::Llm`], the resulting budget is
    /// strictly lower by its positive resolved [`TokenBudget`].
    pub proof fn lemma_converting_llm_to_native_reduces_budget(
        policy: RoutingPolicy,
        actions: Seq<WorkflowAction>,
        idx: int,
        replacement: crate::action::NativeTransition,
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
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::check passes model fields by shared reference"
        )]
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
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::check passes model fields by shared reference"
        )]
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
            clippy::missing_panics_doc,
            reason = "Verus statically proves WorkflowCostSummary::try_new(0, 0, 0, 0) is Ok"
        )]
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
    #[expect(
        clippy::too_many_lines,
        reason = "Verus loop invariants and proof blocks expand the source line span"
    )]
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
    /// Maximum number of atomic transitions projected before stopping early to
    /// witness [`CostSummaryError::TransitionCountOverflow`] (`u16::MAX + 1`).
    const MAX_PROJECTED_ATOMIC_NODES: usize = (u16::MAX as usize) + 1;

    /// Verus-verified monotonic counter enforcing that bounded workflow
    /// projection never records more than [`MAX_PROJECTED_ATOMIC_NODES`]
    /// (`u16::MAX + 1`) atomic transitions across arbitrary composite nesting.
    struct ProjectionBudget {
        observed: usize,
    }

    impl ProjectionBudget {
        #[verifier::type_invariant]
        spec fn inv(self) -> bool {
            self.observed <= MAX_PROJECTED_ATOMIC_NODES
        }

        closed spec fn spec_observed(self) -> usize {
            self.observed
        }

        const fn new() -> (out: Self)
            ensures
                out.spec_observed() == 0,
        {
            Self { observed: 0 }
        }

        fn has_remaining(&self) -> (cont: bool)
            ensures
                cont <==> self.spec_observed() < MAX_PROJECTED_ATOMIC_NODES,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.observed < MAX_PROJECTED_ATOMIC_NODES
        }

        fn try_record_atomic(&mut self) -> (recorded: bool)
            ensures
                recorded <==> old(self).spec_observed() < MAX_PROJECTED_ATOMIC_NODES,
                recorded ==> final(self).spec_observed() == old(self).spec_observed() + 1,
                !recorded ==> final(self).spec_observed() == old(self).spec_observed()
                    && final(self).spec_observed() == MAX_PROJECTED_ATOMIC_NODES,
                final(self).spec_observed() <= MAX_PROJECTED_ATOMIC_NODES,
        {
            proof {
                vstd::prelude::use_type_invariant(&*self);
            }
            if self.observed < MAX_PROJECTED_ATOMIC_NODES {
                self.observed += 1;
                true
            } else {
                false
            }
        }
    }
}

fn project_action_nodes_bounded<G>(
    workflow: &WorkflowNet<WorkflowAction, G>,
    budget: &mut ProjectionBudget,
) -> Vec<ActionTreeNode> {
    let mut nodes = Vec::new();
    for transition in workflow.net().transitions() {
        match transition.body() {
            TransitionBody::Atomic(action) => {
                if !budget.try_record_atomic() {
                    break;
                }
                nodes.push(ActionTreeNode::Atomic(ActionCostKind::from_action(action)));
            }
            TransitionBody::Composite(child) => {
                if !budget.has_remaining() {
                    break;
                }
                nodes.push(ActionTreeNode::Composite(project_action_nodes_bounded(child, budget)));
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
        let mut budget = ProjectionBudget::new();
        let nodes = project_action_nodes_bounded(workflow, &mut budget);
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
#[path = "../tests/unit/routing.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/routing.rs"]
mod proptests;
