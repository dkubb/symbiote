//! Verus-verified size of a compiled net, shared by the compiler and the budget proof.

use alloc::vec::Vec;

#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

use symbiote_kernel::CapabilityId;

use crate::proofs::{
    PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES, PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS,
    PLAN_FIRST_TASK_CAP,
};

verin::verus! {
    /// Limit that a compiled net would exceed, with the count it would require.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum NetSizeError {
        /// `PlanFork` output places exceed [`PETRI_MAX_OUTPUT_PLACES`].
        ForkOutputs(usize),
        /// `PlanJoin` input ports exceed [`PETRI_MAX_INPUT_PORTS`].
        JoinInputs(usize),
        /// `Transition` count exceeds [`PETRI_MAX_TRANSITIONS`].
        Transitions(usize),
        /// `Place` count exceeds [`PETRI_MAX_PLACES`].
        Places(usize),
    }

    /// `Place` and `Transition` counts of a compiled net that fits `symbiote-petri` bounds.
    ///
    /// The compiler and [`crate::proofs::compiled_net_budget`] both size a net with [`Self::try_new`],
    /// so the counts proved here are the counts production checks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct NetSize {
        /// Number of tasks, which is at most the number of `Transition`s.
        tasks: usize,
        /// Exact `Place` count.
        places: usize,
        /// Exact `Transition` count.
        transitions: usize,
        /// Whether a synthetic `PlanFork` precedes the roots.
        has_fork: bool,
        /// Whether a synthetic `PlanJoin` follows the leaves.
        has_join: bool,
    }

    /// Specification: `Place`s between a synthetic step and the `ends` tasks it connects.
    pub(crate) open spec fn spec_synthetic_places(ends: usize) -> int {
        if ends > 1 { ends as int } else { 0 }
    }

    /// Specification: `Transition` count including synthetic `PlanFork` and `PlanJoin`.
    pub(crate) open spec fn spec_net_transitions(tasks: usize, roots: usize, leaves: usize) -> int {
        tasks + (if roots > 1 { 1int } else { 0int }) + (if leaves > 1 { 1int } else { 0int })
    }

    /// Specification: `Place` count including entry, exit and synthetic connections.
    pub(crate) open spec fn spec_net_places(edges: usize, roots: usize, leaves: usize) -> int {
        2 + edges + spec_synthetic_places(roots) + spec_synthetic_places(leaves)
    }

    /// Specification: `count` as reported in a [`NetSizeError`].
    pub(crate) open spec fn spec_reported(count: int) -> int {
        if count > usize::MAX { usize::MAX as int } else { count }
    }

    impl NetSize {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.tasks <= PETRI_MAX_TRANSITIONS
        }

        /// Number of tasks.
        pub(crate) closed spec fn spec_tasks(self) -> usize {
            self.tasks
        }

        /// Assign each task its `CapabilityId`, by canonical task index.
        ///
        /// Total: the type invariant keeps every index inside `1001..=2024`, so no task
        /// needs a substitute capability.
        pub(crate) fn task_capabilities(self) -> (out: Vec<CapabilityId>)
            ensures
                out@.len() == self.spec_tasks(),
                forall|k: int|
                    0 <= k < out@.len() ==> (#[trigger] out@[k])@ == PLAN_FIRST_TASK_CAP + k,
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            let mut out = Vec::with_capacity(self.tasks);
            while out.len() < self.tasks
                invariant
                    self.tasks <= PETRI_MAX_TRANSITIONS,
                    out@.len() <= self.tasks,
                    forall|k: int|
                        0 <= k < out@.len() ==> (#[trigger] out@[k])@ == PLAN_FIRST_TASK_CAP + k,
                decreases self.tasks - out@.len(),
            {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "Verus proves out.len() < PETRI_MAX_TRANSITIONS (1024 <= u16::MAX)"
                )]
                let index = out.len() as u16;
                out.push(CapabilityId::saturating_from_u16(PLAN_FIRST_TASK_CAP + index));
            }
            out
        }

        /// Exact `Place` count.
        pub(crate) closed spec fn spec_places(self) -> usize {
            self.places
        }

        /// Exact `Place` count.
        pub(crate) const fn places(self) -> (out: usize)
            ensures
                out == self.spec_places(),
        {
            self.places
        }

        /// Exact `Transition` count.
        pub(crate) closed spec fn spec_transitions(self) -> usize {
            self.transitions
        }

        /// Exact `Transition` count.
        pub(crate) const fn transitions(self) -> (out: usize)
            ensures
                out == self.spec_transitions(),
        {
            self.transitions
        }

        /// Whether a synthetic `PlanFork` precedes the roots.
        pub(crate) closed spec fn spec_has_fork(self) -> bool {
            self.has_fork
        }

        /// Whether a synthetic `PlanFork` precedes the roots.
        pub(crate) const fn has_fork(self) -> (out: bool)
            ensures
                out == self.spec_has_fork(),
        {
            self.has_fork
        }

        /// Whether a synthetic `PlanJoin` follows the leaves.
        pub(crate) closed spec fn spec_has_join(self) -> bool {
            self.has_join
        }

        /// Whether a synthetic `PlanJoin` follows the leaves.
        pub(crate) const fn has_join(self) -> (out: bool)
            ensures
                out == self.spec_has_join(),
        {
            self.has_join
        }

        /// Size the net for `tasks` tasks joined by `edges` dependencies, or report the first
        /// limit it exceeds. Total: any counts are accepted.
        pub(crate) fn try_new(
            tasks: usize,
            edges: usize,
            roots: usize,
            leaves: usize,
        ) -> (out: Result<Self, NetSizeError>)
            ensures
                out is Ok <==> (
                    spec_synthetic_places(roots) <= PETRI_MAX_OUTPUT_PLACES
                    && spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                    && spec_net_transitions(tasks, roots, leaves) <= PETRI_MAX_TRANSITIONS
                    && spec_net_places(edges, roots, leaves) <= PETRI_MAX_PLACES
                ),
                out matches Ok(size) ==> (
                    size.spec_places() == spec_net_places(edges, roots, leaves)
                    && size.spec_tasks() == tasks
                    && size.spec_transitions() == spec_net_transitions(tasks, roots, leaves)
                    && size.spec_has_fork() == (roots > 1)
                    && size.spec_has_join() == (leaves > 1)
                ),
                out matches Err(NetSizeError::ForkOutputs(count)) ==> (
                    count == roots && count > PETRI_MAX_OUTPUT_PLACES
                ),
                out matches Err(NetSizeError::JoinInputs(count)) ==> (
                    count == leaves && count > PETRI_MAX_INPUT_PORTS
                    && spec_synthetic_places(roots) <= PETRI_MAX_OUTPUT_PLACES
                ),
                out matches Err(NetSizeError::Transitions(count)) ==> (
                    count == spec_reported(spec_net_transitions(tasks, roots, leaves))
                    && count > PETRI_MAX_TRANSITIONS
                    && spec_synthetic_places(roots) <= PETRI_MAX_OUTPUT_PLACES
                    && spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                ),
                out matches Err(NetSizeError::Places(count)) ==> (
                    count == spec_reported(spec_net_places(edges, roots, leaves))
                    && count > PETRI_MAX_PLACES
                    && spec_synthetic_places(roots) <= PETRI_MAX_OUTPUT_PLACES
                    && spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                    && spec_net_transitions(tasks, roots, leaves) <= PETRI_MAX_TRANSITIONS
                ),
        {
            let has_fork = roots > 1;
            let has_join = leaves > 1;
            if has_fork && roots > PETRI_MAX_OUTPUT_PLACES {
                return Err(NetSizeError::ForkOutputs(roots));
            }
            if has_join && leaves > PETRI_MAX_INPUT_PORTS {
                return Err(NetSizeError::JoinInputs(leaves));
            }

            let (fork_transitions, fork_places): (usize, usize) =
                if has_fork { (1, roots) } else { (0, 0) };
            let (join_transitions, join_places): (usize, usize) =
                if has_join { (1, leaves) } else { (0, 0) };
            let transitions = tasks.saturating_add(fork_transitions + join_transitions);
            if transitions > PETRI_MAX_TRANSITIONS {
                return Err(NetSizeError::Transitions(transitions));
            }
            let places = edges.saturating_add(2 + fork_places + join_places);
            if places > PETRI_MAX_PLACES {
                return Err(NetSizeError::Places(places));
            }
            Ok(Self { tasks, places, transitions, has_fork, has_join })
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/net_size.rs"]
mod tests;
