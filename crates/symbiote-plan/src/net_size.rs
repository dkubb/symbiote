//! Verus-verified size of a compiled net, shared by the compiler and the budget proof.

use alloc::vec::Vec;

#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

use symbiote_kernel::CapabilityId;

use crate::domain::MaxTaskTries;
use crate::proofs::{
    PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES, PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS,
    PLAN_FIRST_GATE_CAP, PLAN_FIRST_GATE_PASS_CAP, PLAN_FIRST_TASK_CAP,
};

verin::verus! {
    /// Output-port limit rejection in topological emission order (`PlanFork`, then tasks).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum OutputPortOverflow {
        /// Synthetic `PlanFork` output places exceed [`PETRI_MAX_OUTPUT_PLACES`].
        Fork(usize),
        /// Task at topological index `task_index` exceeds [`PETRI_MAX_OUTPUT_PLACES`] dependents.
        Task {
            /// Topological index of the first overflowing task.
            task_index: usize,
            /// Required output place count of that task.
            count: usize,
        },
    }

    /// Bounded root-count witness produced after validating output-port limits against
    /// [`PETRI_MAX_OUTPUT_PLACES`].
    ///
    /// Its verified guarantees are separate by construction:
    /// - The type invariant retains only `self.roots <= PETRI_MAX_OUTPUT_PLACES`.
    /// - [`Self::try_from_roots_and_max`] verifies summary counts (`roots` and `max_out_degree`).
    /// - [`Self::try_from_plan`] verifies `roots` before `dependents` and reports the first
    ///   overflow in the supplied `dependents` slice order.
    ///
    /// That `roots` and `dependents` come from the filtered `TaskGraph`'s topologically ordered
    /// `Connections` is runtime linkage enforced by the compiler and covered by unit, integration,
    /// and property tests rather than by this struct's type invariant.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct ValidatedOutputPorts {
        /// Validated root count (`<= PETRI_MAX_OUTPUT_PLACES`).
        roots: usize,
    }

    impl ValidatedOutputPorts {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.roots <= PETRI_MAX_OUTPUT_PLACES
        }

        /// Validated root count.
        pub(crate) closed spec fn spec_roots(self) -> usize {
            self.roots
        }

        /// Validate `PlanFork` (`roots`) and per-task direct dependent counts (`dependents`)
        /// in topological emission order (`PlanFork`, then tasks `0..dependents.len()`).
        pub(crate) fn try_from_plan(
            roots: usize,
            dependents: &[usize],
        ) -> (out: Result<Self, OutputPortOverflow>)
            ensures
                out is Ok <==> (
                    roots <= PETRI_MAX_OUTPUT_PLACES
                    && forall|i: int|
                        0 <= i < dependents@.len()
                            ==> (#[trigger] dependents@[i]) <= PETRI_MAX_OUTPUT_PLACES
                ),
                out matches Ok(ports) ==> ports.spec_roots() == roots,
                out matches Err(OutputPortOverflow::Fork(count)) ==> (
                    count == roots && count > PETRI_MAX_OUTPUT_PLACES
                ),
                out matches Err(OutputPortOverflow::Task { task_index, count }) ==> (
                    roots <= PETRI_MAX_OUTPUT_PLACES
                    && task_index < dependents@.len()
                    && count == dependents@[task_index as int]
                    && count > PETRI_MAX_OUTPUT_PLACES
                    && forall|j: int|
                        0 <= j < task_index
                            ==> (#[trigger] dependents@[j]) <= PETRI_MAX_OUTPUT_PLACES
                ),
        {
            if roots > PETRI_MAX_OUTPUT_PLACES {
                return Err(OutputPortOverflow::Fork(roots));
            }
            let mut task_index: usize = 0;
            while task_index < dependents.len()
                invariant
                    roots <= PETRI_MAX_OUTPUT_PLACES,
                    task_index <= dependents@.len(),
                    forall|j: int|
                        0 <= j < task_index
                            ==> (#[trigger] dependents@[j]) <= PETRI_MAX_OUTPUT_PLACES,
                decreases dependents@.len() - task_index,
            {
                let count = dependents[task_index];
                if count > PETRI_MAX_OUTPUT_PLACES {
                    return Err(OutputPortOverflow::Task { task_index, count });
                }
                task_index += 1;
            }
            Ok(Self { roots })
        }

        /// Validate `roots` and summary `max_out_degree` for [`crate::proofs::compiled_net_budget`].
        pub(crate) const fn try_from_roots_and_max(
            roots: usize,
            max_out_degree: usize,
        ) -> (out: Option<Self>)
            ensures
                out is Some <==> (
                    roots <= PETRI_MAX_OUTPUT_PLACES
                    && max_out_degree <= PETRI_MAX_OUTPUT_PLACES
                ),
                out matches Some(ports) ==> ports.spec_roots() == roots,
        {
            if roots > PETRI_MAX_OUTPUT_PLACES || max_out_degree > PETRI_MAX_OUTPUT_PLACES {
                return None;
            }
            Some(Self { roots })
        }
    }

    /// Limit that a compiled net would exceed after output-port validation, with the count it
    /// would require.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum NetSizeError {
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
        /// remaining limit it exceeds after output-port validation. Total: any counts are accepted.
        pub(crate) fn try_new(
            tasks: usize,
            edges: usize,
            output_ports: ValidatedOutputPorts,
            leaves: usize,
        ) -> (out: Result<Self, NetSizeError>)
            ensures
                out is Ok <==> (
                    spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                    && spec_net_transitions(tasks, output_ports.spec_roots(), leaves)
                        <= PETRI_MAX_TRANSITIONS
                    && spec_net_places(edges, output_ports.spec_roots(), leaves) <= PETRI_MAX_PLACES
                ),
                out matches Ok(size) ==> (
                    size.spec_places()
                        == spec_net_places(edges, output_ports.spec_roots(), leaves)
                    && size.spec_tasks() == tasks
                    && size.spec_transitions()
                        == spec_net_transitions(tasks, output_ports.spec_roots(), leaves)
                    && size.spec_has_fork() == (output_ports.spec_roots() > 1)
                    && size.spec_has_join() == (leaves > 1)
                ),
                out matches Err(NetSizeError::JoinInputs(count)) ==> (
                    count == leaves && count > PETRI_MAX_INPUT_PORTS
                ),
                out matches Err(NetSizeError::Transitions(count)) ==> (
                    count
                        == spec_reported(spec_net_transitions(
                            tasks,
                            output_ports.spec_roots(),
                            leaves,
                        ))
                    && count > PETRI_MAX_TRANSITIONS
                    && spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                ),
                out matches Err(NetSizeError::Places(count)) ==> (
                    count
                        == spec_reported(spec_net_places(edges, output_ports.spec_roots(), leaves))
                    && count > PETRI_MAX_PLACES
                    && spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                    && spec_net_transitions(tasks, output_ports.spec_roots(), leaves)
                        <= PETRI_MAX_TRANSITIONS
                ),
        {
            proof {
                vstd::prelude::use_type_invariant(&output_ports);
            }
            let roots = output_ports.roots;
            let has_fork = roots > 1;
            let has_join = leaves > 1;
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

    /// Specification: total unrolled attempts across `tasks` tasks with `max_tries` each.
    pub(crate) open spec fn spec_total_tries(tasks: usize, max_tries: MaxTaskTries) -> int {
        (tasks as int) * (max_tries@ as int)
    }

    /// Specification: `Transition` count for a gate-loop compiled net including a transition per trial.
    pub(crate) open spec fn spec_gate_loop_transitions(
        tasks: usize,
        roots: usize,
        leaves: usize,
        max_tries: MaxTaskTries,
        trials: usize,
    ) -> int {
        trials + 3 * spec_total_tries(tasks, max_tries)
            + (if roots > 1 { 1int } else { 0int })
            + (if leaves > 1 { 1int } else { 0int })
    }

    /// Specification: `Place` count for a gate-loop compiled net including a place per trial.
    pub(crate) open spec fn spec_gate_loop_places(
        edges: usize,
        roots: usize,
        leaves: usize,
        tasks: usize,
        max_tries: MaxTaskTries,
        trials: usize,
    ) -> int {
        2 + edges
            + spec_synthetic_places(roots)
            + spec_synthetic_places(leaves)
            + trials
            + 2 * spec_total_tries(tasks, max_tries)
    }

    /// `Place` and `Transition` counts of an unrolled gate-loop net that fits `symbiote-petri` bounds.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct GateLoopNetSize {
        /// Total unrolled task attempts (`tasks * max_tries`), strictly bounded so `3 * total_tries <= PETRI_MAX_TRANSITIONS`.
        total_tries: usize,
        /// Exact `Place` count.
        places: usize,
        /// Exact `Transition` count.
        transitions: usize,
        /// Whether a synthetic `PlanFork` precedes the roots.
        has_fork: bool,
        /// Whether a synthetic `PlanJoin` follows the leaves.
        has_join: bool,
    }

    impl GateLoopNetSize {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.total_tries <= PETRI_MAX_TRANSITIONS
        }

        /// Total unrolled task attempts (`tasks * max_tries`).
        pub(crate) closed spec fn spec_total_tries_field(self) -> usize {
            self.total_tries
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

        /// Return `(work_cap, gate_cap, gate_pass_cap)` for every unrolled attempt slot `0..total_tries`.
        ///
        /// Total: the type invariant bounds every slot strictly inside all three disjoint
        /// capability ranges (`1001..=2024`, `2025..=3048`, `3049..=4072`).
        pub(crate) fn attempt_capabilities(
            self,
        ) -> (out: Vec<(CapabilityId, CapabilityId, CapabilityId)>)
            ensures
                out@.len() == self.spec_total_tries_field(),
                forall|k: int|
                    0 <= k < out@.len() ==> (
                        (#[trigger] out@[k]).0@ == PLAN_FIRST_TASK_CAP + k
                        && out@[k].1@ == PLAN_FIRST_GATE_CAP + k
                        && out@[k].2@ == PLAN_FIRST_GATE_PASS_CAP + k
                    ),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            let mut out = Vec::with_capacity(self.total_tries);
            while out.len() < self.total_tries
                invariant
                    self.total_tries <= PETRI_MAX_TRANSITIONS,
                    out@.len() <= self.total_tries,
                    forall|k: int|
                        0 <= k < out@.len() ==> (
                            (#[trigger] out@[k]).0@ == PLAN_FIRST_TASK_CAP + k
                            && out@[k].1@ == PLAN_FIRST_GATE_CAP + k
                            && out@[k].2@ == PLAN_FIRST_GATE_PASS_CAP + k
                        ),
                decreases self.total_tries - out@.len(),
            {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "Verus proves out.len() < PETRI_MAX_TRANSITIONS (1024 <= u16::MAX)"
                )]
                let index = out.len() as u16;
                out.push((
                    CapabilityId::saturating_from_u16(PLAN_FIRST_TASK_CAP + index),
                    CapabilityId::saturating_from_u16(PLAN_FIRST_GATE_CAP + index),
                    CapabilityId::saturating_from_u16(PLAN_FIRST_GATE_PASS_CAP + index),
                ));
            }
            out
        }

        /// Size the unrolled gate-loop net for `tasks` tasks with `max_tries` attempts each,
        /// or report the first remaining `symbiote-petri` limit exceeded after output-port
        /// validation. Total: any counts are accepted.
        pub(crate) fn try_new(
            tasks: usize,
            edges: usize,
            output_ports: ValidatedOutputPorts,
            leaves: usize,
            max_tries: MaxTaskTries,
            trials: usize,
        ) -> (out: Result<Self, NetSizeError>)
            ensures
                out is Ok <==> (
                    spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                    && spec_gate_loop_transitions(
                        tasks,
                        output_ports.spec_roots(),
                        leaves,
                        max_tries,
                        trials,
                    ) <= PETRI_MAX_TRANSITIONS
                    && spec_gate_loop_places(
                        edges,
                        output_ports.spec_roots(),
                        leaves,
                        tasks,
                        max_tries,
                        trials,
                    ) <= PETRI_MAX_PLACES
                ),
                out matches Ok(size) ==> (
                    size.spec_places()
                        == spec_gate_loop_places(
                            edges,
                            output_ports.spec_roots(),
                            leaves,
                            tasks,
                            max_tries,
                            trials,
                        )
                    && size.spec_total_tries_field() == spec_total_tries(tasks, max_tries)
                    && size.spec_transitions()
                        == spec_gate_loop_transitions(
                            tasks,
                            output_ports.spec_roots(),
                            leaves,
                            max_tries,
                            trials,
                        )
                    && size.spec_has_fork() == (output_ports.spec_roots() > 1)
                    && size.spec_has_join() == (leaves > 1)
                ),
                out matches Err(NetSizeError::JoinInputs(count)) ==> (
                    count == leaves && count > PETRI_MAX_INPUT_PORTS
                ),
                out matches Err(NetSizeError::Transitions(count)) ==> (
                    count
                        == spec_reported(spec_gate_loop_transitions(
                            tasks,
                            output_ports.spec_roots(),
                            leaves,
                            max_tries,
                            trials,
                        ))
                    && count > PETRI_MAX_TRANSITIONS
                    && spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                ),
                out matches Err(NetSizeError::Places(count)) ==> (
                    count
                        == spec_reported(spec_gate_loop_places(
                            edges,
                            output_ports.spec_roots(),
                            leaves,
                            tasks,
                            max_tries,
                            trials,
                        ))
                    && count > PETRI_MAX_PLACES
                    && spec_synthetic_places(leaves) <= PETRI_MAX_INPUT_PORTS
                    && spec_gate_loop_transitions(
                        tasks,
                        output_ports.spec_roots(),
                        leaves,
                        max_tries,
                        trials,
                    ) <= PETRI_MAX_TRANSITIONS
                ),
        {
            proof {
                vstd::prelude::use_type_invariant(&output_ports);
            }
            let roots = output_ports.roots;
            let has_fork = roots > 1;
            let has_join = leaves > 1;
            if has_join && leaves > PETRI_MAX_INPUT_PORTS {
                return Err(NetSizeError::JoinInputs(leaves));
            }

            let (fork_transitions, fork_places): (usize, usize) =
                if has_fork { (1, roots) } else { (0, 0) };
            let (join_transitions, join_places): (usize, usize) =
                if has_join { (1, leaves) } else { (0, 0) };

            let tries = max_tries.as_usize();
            let total_tries = tasks.saturating_mul(tries);
            let task_transitions = total_tries.saturating_mul(3).saturating_add(trials);
            let transitions = task_transitions.saturating_add(fork_transitions + join_transitions);
            if transitions > PETRI_MAX_TRANSITIONS {
                return Err(NetSizeError::Transitions(transitions));
            }

            let internal_places = total_tries.saturating_mul(2).saturating_add(trials);
            let places = edges
                .saturating_add(2 + fork_places + join_places)
                .saturating_add(internal_places);
            if places > PETRI_MAX_PLACES {
                return Err(NetSizeError::Places(places));
            }
            Ok(Self { total_tries, places, transitions, has_fork, has_join })
        }
    }
}
