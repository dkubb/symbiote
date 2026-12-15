//! Verus-verified structural capacity, capability-disjointness, and topological-order proofs.

use alloc::vec::Vec;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int};

use symbiote_petri::{MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PortKind};

use crate::domain::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID,
};

const _: () = assert!(PETRI_MAX_PLACES == MAX_PLACES);
const _: () = assert!(PETRI_MAX_TRANSITIONS == MAX_TRANSITIONS);
const _: () = assert!(PETRI_MAX_INPUT_PORTS == MAX_INPUT_PORTS);
const _: () = assert!(PETRI_MAX_OUTPUT_PLACES == MAX_OUTPUT_PLACES);
const _: () = assert!(PLAN_FIRST_TASK_CAP == FIRST_TASK_CAPABILITY_ID);
const _: () = assert!(PLAN_LAST_TASK_CAP == LAST_TASK_CAPABILITY_ID);
const _: () = assert!(
    PLAN_LAST_TASK_CAP as usize == PLAN_FIRST_TASK_CAP as usize + PETRI_MAX_TRANSITIONS - 1
);
const _: () = assert!(PLAN_FORK_CAP_RAW == CAP_PLAN_FORK.as_u16());
const _: () = assert!(PLAN_JOIN_CAP_RAW == CAP_PLAN_JOIN.as_u16());

/// Topological counts summarizing a filtered `TaskGraph` prior to `WorkflowNet` compilation.
#[verin::model]
#[verin::check(
    InconsistentTopology,
    "task topology counts must satisfy acyclic DAG degree invariants",
    exec = Self::check_consistent,
    spec = Self::spec_consistent
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanTopology {
    /// Number of tasks in the filtered subgraph (`0..=1024`).
    #[verin(0..=1024)]
    tasks: usize,
    /// Number of internal dependency edges (`0..=65536`).
    #[verin(0..=65536)]
    edges: usize,
    /// Number of root tasks with zero in-subgraph dependencies (`0..=1024`).
    #[verin(0..=1024)]
    roots: usize,
    /// Number of leaf tasks with zero in-subgraph dependents (`0..=1024`).
    #[verin(0..=1024)]
    leaves: usize,
    /// Maximum in-subgraph dependency count across all tasks (`0..=1024`).
    #[verin(0..=1024)]
    max_in_degree: usize,
    /// Maximum in-subgraph dependent count across all tasks (`0..=1024`).
    #[verin(0..=1024)]
    max_out_degree: usize,
}

/// Exact `Place` and `Transition` resource budget verified against `symbiote-petri` bounds.
#[verin::model]
#[verin::check(
    MissingTask,
    "a compiled budget must leave at least one task transition after synthetic fork/join",
    exec = Self::check_has_task,
    spec = Self::spec_has_task
)]
#[verin::check(
    InconsistentCounts,
    "compiled budget place and transition counts must satisfy compiled workflow structural lower bounds",
    exec = Self::check_consistent_counts,
    spec = Self::spec_consistent_counts
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompiledBudget {
    /// Exact `Place` count in `2..=1024`.
    #[verin(2..=1024)]
    places: usize,
    /// Exact `Transition` count in `1..=1024`.
    #[verin(1..=1024)]
    transitions: usize,
    /// Synthetic `PlanFork` `Transition` count (`0` or `1`).
    #[verin(0..=1)]
    fork_transitions: usize,
    /// Synthetic `PlanJoin` `Transition` count (`0` or `1`).
    #[verin(0..=1)]
    join_transitions: usize,
}

verin::verus! {
    /// Local mirror of `symbiote_petri::MAX_PLACES` verified at compile time.
    pub const PETRI_MAX_PLACES: usize = 1024;

    /// Local mirror of `symbiote_petri::MAX_TRANSITIONS` verified at compile time.
    pub const PETRI_MAX_TRANSITIONS: usize = 1024;

    /// Local mirror of `symbiote_petri::MAX_INPUT_PORTS` verified at compile time.
    pub const PETRI_MAX_INPUT_PORTS: usize = 64;

    /// Local mirror of `symbiote_petri::MAX_OUTPUT_PLACES` verified at compile time.
    pub const PETRI_MAX_OUTPUT_PLACES: usize = 64;

    /// Local mirror of `CAP_PLAN_FORK` raw `u16` value (`1`).
    pub const PLAN_FORK_CAP_RAW: u16 = 1;

    /// Local mirror of `CAP_PLAN_JOIN` raw `u16` value (`2`).
    pub const PLAN_JOIN_CAP_RAW: u16 = 2;

    /// Local mirror of `FIRST_TASK_CAPABILITY_ID` (`1001`).
    pub const PLAN_FIRST_TASK_CAP: u16 = 1001;

    /// Local mirror of `LAST_TASK_CAPABILITY_ID` (`2024`).
    pub const PLAN_LAST_TASK_CAP: u16 = 2024;

    impl PlanTopology {
        /// Specification predicate enforcing finite simple DAG structural invariants:
        ///
        /// - Empty graphs (`tasks == 0`) have zero edges, roots, leaves, and degrees.
        /// - Edgeless non-empty graphs (`tasks >= 1 && edges == 0`) have every task as
        ///   both a root and a leaf (`roots == tasks && leaves == tasks`) with zero
        ///   in-degree and out-degree.
        /// - Non-empty graphs with edges (`tasks >= 1 && edges > 0`) have at least one
        ///   root and one leaf, strictly fewer than `tasks` roots and leaves, positive
        ///   bounded degrees, edge counts consistent with non-root/non-leaf counts,
        ///   and at most `tasks * (tasks - 1) / 2` simple-DAG edges.
        pub open spec fn spec_consistent(
            tasks: usize,
            edges: usize,
            roots: usize,
            leaves: usize,
            max_in_degree: usize,
            max_out_degree: usize,
        ) -> bool {
            if tasks == 0 {
                edges == 0
                    && roots == 0
                    && leaves == 0
                    && max_in_degree == 0
                    && max_out_degree == 0
            } else if edges == 0 {
                roots == tasks
                    && leaves == tasks
                    && max_in_degree == 0
                    && max_out_degree == 0
            } else {
                roots >= 1
                    && roots < tasks
                    && leaves >= 1
                    && leaves < tasks
                    && max_in_degree >= 1
                    && max_in_degree <= tasks - leaves
                    && max_in_degree <= edges
                    && max_out_degree >= 1
                    && max_out_degree <= tasks - roots
                    && max_out_degree <= edges
                    && edges >= tasks - roots
                    && max_in_degree - 1 <= edges - (tasks - roots)
                    && (edges - 1) / (max_in_degree as int) < tasks - roots
                    && edges >= tasks - leaves
                    && max_out_degree - 1 <= edges - (tasks - leaves)
                    && (edges - 1) / (max_out_degree as int) < tasks - leaves
                    && (edges as int) <= if (roots as int) + (leaves as int) <= (tasks as int) {
                        (tasks as int) * ((tasks - 1) as int) / 2
                            - (roots as int) * ((roots - 1) as int) / 2
                            - (leaves as int) * ((leaves - 1) as int) / 2
                    } else {
                        ((tasks - leaves) as int) * ((tasks - roots) as int)
                    }
            }
        }

        /// Executable predicate matching [`Self::spec_consistent`].
        #[inline]
        const fn check_consistent(
            tasks: &usize,
            edges: &usize,
            roots: &usize,
            leaves: &usize,
            max_in_degree: &usize,
            max_out_degree: &usize,
        ) -> (out: bool)
            ensures
                out == Self::spec_consistent(
                    *tasks,
                    *edges,
                    *roots,
                    *leaves,
                    *max_in_degree,
                    *max_out_degree,
                ),
        {
            let tasks = *tasks;
            let edges = *edges;
            let roots = *roots;
            let leaves = *leaves;
            let max_in_degree = *max_in_degree;
            let max_out_degree = *max_out_degree;

            if tasks == 0 {
                edges == 0
                    && roots == 0
                    && leaves == 0
                    && max_in_degree == 0
                    && max_out_degree == 0
            } else if edges == 0 {
                roots == tasks
                    && leaves == tasks
                    && max_in_degree == 0
                    && max_out_degree == 0
            } else if roots >= 1
                && roots < tasks
                && leaves >= 1
                && leaves < tasks
                && max_in_degree >= 1
                && max_in_degree <= tasks - leaves
                && max_in_degree <= edges
                && max_out_degree >= 1
                && max_out_degree <= tasks - roots
                && max_out_degree <= edges
                && edges >= tasks - roots
                && max_in_degree - 1 <= edges - (tasks - roots)
                && (edges - 1) / max_in_degree < tasks - roots
                && edges >= tasks - leaves
                && max_out_degree - 1 <= edges - (tasks - leaves)
                && (edges - 1) / max_out_degree < tasks - leaves
            {
                let t = tasks as u128;
                let r = roots as u128;
                let l = leaves as u128;
                proof {
                    assert((t as int) * ((t - 1) as int) <= u128::MAX as int)
                        by (nonlinear_arith)
                        requires
                            2 <= t as int,
                            t as int <= u64::MAX as int;
                    if r + l <= t {
                        assert(
                            (r as int) * ((r - 1) as int) / 2
                                + (l as int) * ((l - 1) as int) / 2
                                <= (t as int) * ((t - 1) as int) / 2
                        ) by (nonlinear_arith)
                            requires
                                1 <= r as int,
                                1 <= l as int,
                                (r as int) + (l as int) <= t as int;
                    } else {
                        assert(((t - l) as int) * ((t - r) as int) <= u128::MAX as int)
                            by (nonlinear_arith)
                            requires
                                1 <= r as int,
                                (r as int) < (t as int),
                                1 <= l as int,
                                (l as int) < (t as int),
                                t as int <= u64::MAX as int;
                    }
                }
                let max_edges = if r + l <= t {
                    t * (t - 1) / 2 - r * (r - 1) / 2 - l * (l - 1) / 2
                } else {
                    (t - l) * (t - r)
                };
                (edges as u128) <= max_edges
            } else {
                false
            }
        }
    }

    impl CompiledBudget {
        /// Specification predicate enforcing that at least one `PlanTask` `Transition`
        /// remains after accounting for synthetic `PlanFork` and `PlanJoin` counts.
        pub open spec fn spec_has_task(
            _places: usize,
            transitions: usize,
            fork: usize,
            join: usize,
        ) -> bool {
            fork + join < transitions
        }

        /// Executable predicate matching [`Self::spec_has_task`].
        #[inline]
        const fn check_has_task(
            places: &usize,
            transitions: &usize,
            fork: &usize,
            join: &usize,
        ) -> (ok: bool)
            ensures
                ok == Self::spec_has_task(*places, *transitions, *fork, *join),
        {
            let _ = places;
            *fork < *transitions && *join < *transitions - *fork
        }

        /// Specification predicate enforcing compiled `WorkflowNet` place and
        /// transition structural lower and upper bounds:
        ///
        /// - Single-root single-leaf plans (`fork == 0 && join == 0`, `tasks == transitions`):
        ///   `transitions + 1 <= places <= 2 + tasks * (tasks - 1) / 2`
        ///   (in particular `transitions == 1` forces `places == 2`, and `transitions == 2` forces `places == 3`).
        /// - Single-synthetic plans (`fork + join == 1`, `tasks == transitions - 1 >= 3`):
        ///   `transitions + 2 <= places <= 3 + tasks * (tasks - 1) / 2`.
        /// - Fork-and-join plans (`fork == 1 && join == 1`, `tasks == transitions - 2 >= 2`):
        ///   `transitions + 2 <= places <= 2 + 2 * tasks` for `tasks <= 3`,
        ///   and `transitions + 2 <= places <= 4 + tasks * (tasks - 1) / 2` for `tasks >= 4`.
        pub open spec fn spec_consistent_counts(
            places: usize,
            transitions: usize,
            fork: usize,
            join: usize,
        ) -> bool {
            if fork == 0 && join == 0 {
                transitions >= 1
                    && places >= transitions + 1
                    && (places as int)
                        <= 2 + (transitions as int) * ((transitions - 1) as int) / 2
            } else {
                fork <= 1
                    && join <= 1
                    && transitions >= 4
                    && places >= transitions + 2
                    && (places as int) <= if fork == 1 && join == 1 {
                        let tasks = (transitions - 2) as int;
                        if tasks <= 3 {
                            2 + 2 * tasks
                        } else {
                            4 + tasks * (tasks - 1) / 2
                        }
                    } else {
                        let tasks = (transitions - 1) as int;
                        3 + tasks * (tasks - 1) / 2
                    }
            }
        }

        /// Executable predicate matching [`Self::spec_consistent_counts`].
        #[inline]
        const fn check_consistent_counts(
            places: &usize,
            transitions: &usize,
            fork: &usize,
            join: &usize,
        ) -> (ok: bool)
            ensures
                ok == Self::spec_consistent_counts(*places, *transitions, *fork, *join),
        {
            let places = *places;
            let transitions = *transitions;
            let fork = *fork;
            let join = *join;

            if fork == 0 && join == 0 {
                if transitions < 1 || places <= transitions {
                    return false;
                }
                let t = transitions as u128;
                proof {
                    assert((t as int) * ((t - 1) as int) <= u128::MAX as int)
                        by (nonlinear_arith)
                        requires
                            1 <= t as int,
                            t as int <= u64::MAX as int;
                    assert(2 + (t as int) * ((t - 1) as int) / 2 <= u128::MAX as int)
                        by (nonlinear_arith)
                        requires
                            1 <= t as int,
                            t as int <= u64::MAX as int;
                }
                (places as u128) <= 2u128 + t * (t - 1) / 2
            } else if fork <= 1 && join <= 1 && transitions >= 4 && places >= 2 && places - 2 >= transitions {
                let tasks = if fork == 1 && join == 1 {
                    (transitions - 2) as u128
                } else {
                    (transitions - 1) as u128
                };
                proof {
                    assert((tasks as int) * ((tasks - 1) as int) <= u128::MAX as int)
                        by (nonlinear_arith)
                        requires
                            2 <= tasks as int,
                            tasks as int <= u64::MAX as int;
                    assert(4 + (tasks as int) * ((tasks - 1) as int) / 2 <= u128::MAX as int)
                        by (nonlinear_arith)
                        requires
                            2 <= tasks as int,
                            tasks as int <= u64::MAX as int;
                }
                let max_places = if fork == 1 && join == 1 {
                    if tasks <= 3 {
                        2u128 + 2u128 * tasks
                    } else {
                        4u128 + tasks * (tasks - 1) / 2
                    }
                } else {
                    3u128 + tasks * (tasks - 1) / 2
                };
                (places as u128) <= max_places
            } else {
                false
            }
        }

        /// Return `true` when compilation inserts a synthetic `PlanFork` `Transition`.
        #[inline]
        #[must_use]
        pub const fn has_fork(self) -> (out: bool)
            ensures
                out == (self.spec_fork_transitions() == 1usize),
        {
            *self.fork_transitions() == 1
        }

        /// Return `true` when compilation inserts a synthetic `PlanJoin` `Transition`.
        #[inline]
        #[must_use]
        pub const fn has_join(self) -> (out: bool)
            ensures
                out == (self.spec_join_transitions() == 1usize),
        {
            *self.join_transitions() == 1
        }
    }

    /// Compute the exact `Place` and `Transition` budget for compiling `topology`,
    /// or `None` when `topology` is empty or exceeds `symbiote_petri` place,
    /// transition, or port bounds.
    #[inline]
    #[must_use]
    pub fn compiled_net_budget(topology: PlanTopology) -> (out: Option<CompiledBudget>)
        ensures
            out.is_some() <==> (
                topology.spec_tasks() > 0
                && topology.spec_max_in_degree() <= PETRI_MAX_INPUT_PORTS
                && topology.spec_max_out_degree() <= PETRI_MAX_OUTPUT_PLACES
                && (topology.spec_roots() <= 1 || topology.spec_roots() <= PETRI_MAX_OUTPUT_PLACES)
                && (topology.spec_leaves() <= 1 || topology.spec_leaves() <= PETRI_MAX_INPUT_PORTS)
                && topology.spec_tasks() + (if topology.spec_roots() > 1 { 1int } else { 0int })
                    + (if topology.spec_leaves() > 1 { 1int } else { 0int }) <= PETRI_MAX_TRANSITIONS
                && 2 + topology.spec_edges()
                    + (if topology.spec_roots() > 1 { topology.spec_roots() } else { 0usize })
                    + (if topology.spec_leaves() > 1 { topology.spec_leaves() } else { 0usize })
                    <= PETRI_MAX_PLACES
            ),
            out matches Some(budget) ==> (
                topology.spec_tasks() >= 1
                && topology.spec_roots() >= 1
                && topology.spec_leaves() >= 1
                && topology.spec_roots() <= topology.spec_tasks()
                && topology.spec_leaves() <= topology.spec_tasks()
                && (topology.spec_edges() == 0 ==> (
                    topology.spec_roots() == topology.spec_tasks()
                    && topology.spec_leaves() == topology.spec_tasks()
                ))
                && (topology.spec_edges() > 0 ==> (
                    topology.spec_roots() < topology.spec_tasks()
                    && topology.spec_leaves() < topology.spec_tasks()
                ))
                && topology.spec_max_in_degree() <= PETRI_MAX_INPUT_PORTS
                && topology.spec_max_out_degree() <= PETRI_MAX_OUTPUT_PLACES
                && budget.spec_fork_transitions() == (if topology.spec_roots() > 1 { 1usize } else { 0usize })
                && budget.spec_join_transitions() == (if topology.spec_leaves() > 1 { 1usize } else { 0usize })
                && budget.spec_transitions() == topology.spec_tasks() + budget.spec_fork_transitions() + budget.spec_join_transitions()
                && budget.spec_places() == 2 + topology.spec_edges()
                    + (if topology.spec_roots() > 1 { topology.spec_roots() } else { 0usize })
                    + (if topology.spec_leaves() > 1 { topology.spec_leaves() } else { 0usize })
                && budget.spec_places() >= 2
                && budget.spec_places() <= PETRI_MAX_PLACES
                && budget.spec_transitions() >= 1
                && budget.spec_transitions() <= PETRI_MAX_TRANSITIONS
                && (topology.spec_roots() > 1 ==> topology.spec_roots() <= PETRI_MAX_OUTPUT_PLACES)
                && (topology.spec_leaves() > 1 ==> topology.spec_leaves() <= PETRI_MAX_INPUT_PORTS)
            ),
    {
        let tasks = *topology.tasks();
        let edges = *topology.edges();
        let roots = *topology.roots();
        let leaves = *topology.leaves();
        let max_in_degree = *topology.max_in_degree();
        let max_out_degree = *topology.max_out_degree();

        if tasks == 0
            || edges > PETRI_MAX_PLACES
            || max_in_degree > PETRI_MAX_INPUT_PORTS
            || max_out_degree > PETRI_MAX_OUTPUT_PLACES
        {
            return None;
        }

        #[expect(
            clippy::bool_to_int_with_if,
            reason = "Verus exec proof keeps explicit branch instead of usize::from(bool)"
        )]
        let fork_transitions: usize = if roots > 1 { 1 } else { 0 };
        #[expect(
            clippy::bool_to_int_with_if,
            reason = "Verus exec proof keeps explicit branch instead of usize::from(bool)"
        )]
        let join_transitions: usize = if leaves > 1 { 1 } else { 0 };
        let fork_places: usize = if roots > 1 { roots } else { 0 };
        let join_places: usize = if leaves > 1 { leaves } else { 0 };

        if fork_places > PETRI_MAX_OUTPUT_PLACES || join_places > PETRI_MAX_INPUT_PORTS {
            return None;
        }

        let transitions = tasks + fork_transitions + join_transitions;
        if transitions > PETRI_MAX_TRANSITIONS {
            return None;
        }

        let places = 2 + edges + fork_places + join_places;
        if places > PETRI_MAX_PLACES {
            return None;
        }

        proof {
            if fork_transitions == 0 && join_transitions == 0 {
                assert(roots == 1 && leaves == 1);
                if edges == 0 {
                    assert(tasks == 1 && places == 2);
                } else {
                    assert(roots + leaves <= tasks);
                    assert(
                        (places as int)
                            <= 2 + (tasks as int) * ((tasks - 1) as int) / 2
                    );
                }
                assert(CompiledBudget::spec_consistent_counts(
                    places,
                    transitions,
                    fork_transitions,
                    join_transitions,
                ));
            } else if fork_transitions == 1 && join_transitions == 0 {
                assert(roots >= 2 && leaves == 1 && edges > 0 && roots + leaves <= tasks);
                assert((roots as int) - (roots as int) * ((roots - 1) as int) / 2 <= 1)
                    by (nonlinear_arith)
                    requires
                        2 <= roots as int;
                assert(CompiledBudget::spec_consistent_counts(
                    places,
                    transitions,
                    fork_transitions,
                    join_transitions,
                ));
            } else if fork_transitions == 0 && join_transitions == 1 {
                assert(roots == 1 && leaves >= 2 && edges > 0 && roots + leaves <= tasks);
                assert((leaves as int) - (leaves as int) * ((leaves - 1) as int) / 2 <= 1)
                    by (nonlinear_arith)
                    requires
                        2 <= leaves as int;
                assert(CompiledBudget::spec_consistent_counts(
                    places,
                    transitions,
                    fork_transitions,
                    join_transitions,
                ));
            } else {
                assert(fork_transitions == 1 && join_transitions == 1 && roots >= 2 && leaves >= 2);
                if edges == 0 {
                    assert(roots == tasks && leaves == tasks && tasks >= 2);
                    if tasks > 3 {
                        assert(
                            2 + 2 * (tasks as int)
                                <= 4 + (tasks as int) * ((tasks - 1) as int) / 2
                        ) by (nonlinear_arith)
                            requires
                                4 <= tasks as int;
                    }
                } else if (roots as int) + (leaves as int) <= (tasks as int) {
                    assert(tasks >= 4);
                    assert(
                        (roots as int) - (roots as int) * ((roots - 1) as int) / 2 <= 1
                            && (leaves as int) - (leaves as int) * ((leaves - 1) as int) / 2 <= 1
                    ) by (nonlinear_arith)
                        requires
                            2 <= roots as int,
                            2 <= leaves as int;
                } else if tasks > 3 {
                    assert(
                        2 + ((tasks - leaves) as int) * ((tasks - roots) as int)
                            + (roots as int) + (leaves as int)
                            <= 4 + (tasks as int) * ((tasks - 1) as int) / 2
                    ) by (nonlinear_arith)
                        requires
                            4 <= tasks as int,
                            2 <= roots as int,
                            (roots as int) < (tasks as int),
                            2 <= leaves as int,
                            (leaves as int) < (tasks as int),
                            (roots as int) + (leaves as int) > (tasks as int);
                } else {
                    assert(tasks == 3 && roots == 2 && leaves == 2);
                    assert(((tasks - leaves) as int) * ((tasks - roots) as int) == 1)
                        by (nonlinear_arith)
                        requires
                            tasks == 3,
                            roots == 2,
                            leaves == 2;
                    assert(edges <= 1);
                }
                assert(CompiledBudget::spec_consistent_counts(
                    places,
                    transitions,
                    fork_transitions,
                    join_transitions,
                ));
            }
        }

        CompiledBudget::try_new(places, transitions, fork_transitions, join_transitions).ok()
    }

    /// Map a canonical topological task index (`0..PETRI_MAX_TRANSITIONS`) to its
    /// raw `CapabilityId` value (`1001..=2024`), guaranteed disjoint from
    /// `CAP_PLAN_FORK` (`1`) and `CAP_PLAN_JOIN` (`2`).
    #[inline]
    #[must_use]
    pub const fn task_capability_raw(task_index: usize) -> (out: Option<u16>)
        ensures
            out matches Some(cap) ==> (
                task_index < PETRI_MAX_TRANSITIONS
                && cap as usize == PLAN_FIRST_TASK_CAP as usize + task_index
                && cap >= PLAN_FIRST_TASK_CAP
                && cap <= PLAN_LAST_TASK_CAP
                && cap != PLAN_FORK_CAP_RAW
                && cap != PLAN_JOIN_CAP_RAW
            ),
            out.is_none() ==> task_index >= PETRI_MAX_TRANSITIONS,
    {
        if task_index >= PETRI_MAX_TRANSITIONS {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "task_index < PETRI_MAX_TRANSITIONS guarantees PLAN_FIRST_TASK_CAP + task_index fits in u16"
        )]
        Some((PLAN_FIRST_TASK_CAP as usize + task_index) as u16)
    }

    /// Proof that distinct task indices map to strictly increasing, collision-free
    /// `CapabilityId` values disjoint from synthetic fork and join capabilities.
    pub proof fn lemma_task_capability_injective(i: usize, j: usize)
        requires
            i < j,
            j < PETRI_MAX_TRANSITIONS,
        ensures
            PLAN_FIRST_TASK_CAP as usize + i < PLAN_FIRST_TASK_CAP as usize + j,
            PLAN_FIRST_TASK_CAP as usize + i != PLAN_FORK_CAP_RAW as usize,
            PLAN_FIRST_TASK_CAP as usize + i != PLAN_JOIN_CAP_RAW as usize,
            PLAN_FIRST_TASK_CAP as usize + j != PLAN_FORK_CAP_RAW as usize,
            PLAN_FIRST_TASK_CAP as usize + j != PLAN_JOIN_CAP_RAW as usize,
    {
    }

    /// Specification predicate: `true` when directed edge `(u, v)` strictly increases
    /// in topological rank under `positions`.
    pub open spec fn spec_edge_topological(positions: Seq<usize>, edge: (usize, usize)) -> bool {
        edge.0 < positions.len()
            && edge.1 < positions.len()
            && positions[edge.0 as int] < positions[edge.1 as int]
    }

    /// Check that every edge in `edges[lo..hi]` strictly increases in topological rank
    /// using balanced divide-and-conquer (`O(log n)` stack depth).
    fn check_topological_range(
        positions: &[usize],
        edges: &[(usize, usize)],
        lo: usize,
        hi: usize,
    ) -> (out: bool)
        requires
            lo <= hi <= edges@.len(),
        ensures
            out <==> (forall|k: int|
                lo <= k < hi ==> spec_edge_topological(positions@, #[trigger] edges@[k])),
        decreases hi - lo,
    {
        let len = hi - lo;
        if len == 0 {
            return true;
        }
        if len == 1 {
            let edge = edges[lo];
            return edge.0 < positions.len()
                && edge.1 < positions.len()
                && positions[edge.0] < positions[edge.1];
        }
        let mid = lo + len / 2;
        if !check_topological_range(positions, edges, lo, mid) {
            return false;
        }
        check_topological_range(positions, edges, mid, hi)
    }

    /// Verify that every directed dependency edge `(u, v)` in `edges` strictly
    /// respects the topological rank map `positions` (`positions[u] < positions[v]`).
    #[must_use]
    pub fn is_topologically_ordered(
        positions: &[usize],
        edges: &[(usize, usize)],
    ) -> (out: bool)
        ensures
            out <==> (forall|k: int|
                0 <= k < edges@.len() ==> spec_edge_topological(positions@, #[trigger] edges@[k])),
    {
        check_topological_range(positions, edges, 0, edges.len())
    }

    /// Specification predicate: every directed edge `(u, v)` in `edges` satisfies
    /// `u < v < node_count`.
    pub open spec fn spec_edges_strictly_topological(
        node_count: usize,
        edges: Seq<(usize, usize)>,
    ) -> bool {
        forall|k: int|
            0 <= k < edges.len() ==> (
                (#[trigger] edges[k]).0 < edges[k].1
                && edges[k].1 < node_count
            )
    }

    /// Specification predicate: `true` when directed edge `(u, v)` appears in `edges`.
    pub open spec fn spec_has_edge(edges: Seq<(usize, usize)>, u: int, v: int) -> bool {
        exists|k: int|
            0 <= k < edges.len()
            && (#[trigger] edges[k]).0 as int == u
            && edges[k].1 as int == v
    }

    /// Specification predicate: `true` when `path` is a valid non-empty forward edge
    /// path from `u` to `v` in `edges`.
    pub open spec fn spec_is_path(
        edges: Seq<(usize, usize)>,
        path: Seq<int>,
        u: int,
        v: int,
    ) -> bool {
        path.len() >= 2
            && path[0] == u
            && path[path.len() - 1] == v
            && (forall|i: int|
                0 <= i && i < path.len() - 1 ==> (
                    #[trigger] path[i] < path[i + 1]
                    && spec_has_edge(edges, path[i], path[i + 1])
                ))
    }

    /// Specification predicate: `true` when `u` strictly reaches `v` (`u ->+ v`)
    /// along forward topological edges in `edges`.
    pub open spec fn spec_reachable(edges: Seq<(usize, usize)>, u: int, v: int) -> bool {
        exists|path: Seq<int>| #[trigger] spec_is_path(edges, path, u, v)
    }

    /// Specification predicate: `true` when `(u, v)` is transitively redundant
    /// (`u ->+ w -> v` for some intermediate dependency `w` of `v`).
    pub open spec fn spec_is_transitive_edge(edges: Seq<(usize, usize)>, u: int, v: int) -> bool {
        exists|w: int|
            u < w && w < v
            && #[trigger] spec_reachable(edges, u, w)
            && spec_has_edge(edges, w, v)
    }

    /// Specification predicate: `true` when `(u, v)` is a non-transitive dependency edge.
    pub open spec fn spec_has_reduced_edge(edges: Seq<(usize, usize)>, u: int, v: int) -> bool {
        spec_has_edge(edges, u, v) && !spec_is_transitive_edge(edges, u, v)
    }

    /// Specification predicate: `true` when `path` is a valid non-empty forward path
    /// from `u` to `v` using only non-transitive (`PortKind::Dependency`) edges.
    pub open spec fn spec_is_reduced_path(
        edges: Seq<(usize, usize)>,
        path: Seq<int>,
        u: int,
        v: int,
    ) -> bool {
        path.len() >= 2
            && path[0] == u
            && path[path.len() - 1] == v
            && (forall|i: int|
                0 <= i && i < path.len() - 1 ==> (
                    #[trigger] path[i] < path[i + 1]
                    && spec_has_reduced_edge(edges, path[i], path[i + 1])
                ))
    }

    /// Specification predicate: `true` when `u` strictly reaches `v` using only
    /// non-transitive (`PortKind::Dependency`) edges.
    pub open spec fn spec_reduced_reachable(edges: Seq<(usize, usize)>, u: int, v: int) -> bool {
        exists|path: Seq<int>| #[trigger] spec_is_reduced_path(edges, path, u, v)
    }

    /// Prove that every valid forward path is strictly increasing from `path[0]` to `path[len - 1]`.
    proof fn lemma_path_strictly_increasing(
        edges: Seq<(usize, usize)>,
        path: Seq<int>,
        u: int,
        v: int,
    )
        requires
            spec_is_path(edges, path, u, v),
        ensures
            u < v,
        decreases path.len(),
    {
        if path.len() == 2 {
            assert(path[0] < path[1]);
        } else {
            let prefix = path.subrange(0, path.len() - 1);
            let w = path[path.len() - 2];
            assert forall|i: int| 0 <= i && i < prefix.len() - 1 implies (
                #[trigger] prefix[i] < prefix[i + 1]
                && spec_has_edge(edges, prefix[i], prefix[i + 1])
            ) by {
                assert(prefix[i] == path[i]);
                assert(prefix[i + 1] == path[i + 1]);
            };
            lemma_path_strictly_increasing(edges, prefix, u, w);
            assert(path[path.len() - 2] < path[path.len() - 1]);
        }
    }

    /// Forward direction: `spec_reachable(edges, u, v)` implies `u < v` and either a direct
    /// edge `(u, v)` or a transitive witness `u ->+ w -> v`.
    proof fn lemma_reachable_to_edge_or_transitive(edges: Seq<(usize, usize)>, u: int, v: int)
        requires
            spec_reachable(edges, u, v),
        ensures
            u < v,
            spec_has_edge(edges, u, v) || spec_is_transitive_edge(edges, u, v),
    {
        let path = choose|path: Seq<int>| #[trigger] spec_is_path(edges, path, u, v);
        lemma_path_strictly_increasing(edges, path, u, v);
        if path.len() == 2 {
            assert(path[0] == u && path[1] == v);
            assert(spec_has_edge(edges, u, v));
        } else {
            let prefix = path.subrange(0, path.len() - 1);
            let w = path[path.len() - 2];
            assert forall|i: int| 0 <= i && i < prefix.len() - 1 implies (
                #[trigger] prefix[i] < prefix[i + 1]
                && spec_has_edge(edges, prefix[i], prefix[i + 1])
            ) by {
                assert(prefix[i] == path[i]);
                assert(prefix[i + 1] == path[i + 1]);
            };
            assert(spec_is_path(edges, prefix, u, w));
            lemma_path_strictly_increasing(edges, prefix, u, w);
            assert(spec_reachable(edges, u, w));
            assert(path[path.len() - 2] < path[path.len() - 1]);
            assert(spec_has_edge(edges, w, v));
            assert(spec_is_transitive_edge(edges, u, v));
        }
    }

    /// Reverse direction: a direct forward edge or transitive witness implies `spec_reachable`.
    proof fn lemma_edge_or_transitive_to_reachable(edges: Seq<(usize, usize)>, u: int, v: int)
        requires
            u < v,
            spec_has_edge(edges, u, v) || spec_is_transitive_edge(edges, u, v),
        ensures
            spec_reachable(edges, u, v),
    {
        if spec_has_edge(edges, u, v) {
            let path = vstd::prelude::seq![u, v];
            assert(path.len() == 2);
            assert(path[0] == u && path[1] == v);
            assert forall|i: int| 0 <= i && i < path.len() - 1 implies (
                #[trigger] path[i] < path[i + 1]
                && spec_has_edge(edges, path[i], path[i + 1])
            ) by {
                assert(i == 0);
            };
            assert(spec_is_path(edges, path, u, v));
        } else {
            let w = choose|w: int|
                u < w && w < v
                && #[trigger] spec_reachable(edges, u, w)
                && spec_has_edge(edges, w, v);
            let prefix = choose|path: Seq<int>| #[trigger] spec_is_path(edges, path, u, w);
            let full = prefix.push(v);
            assert forall|i: int| 0 <= i && i < full.len() - 1 implies (
                #[trigger] full[i] < full[i + 1]
                && spec_has_edge(edges, full[i], full[i + 1])
            ) by {
                if i < prefix.len() - 1 {
                    assert(full[i] == prefix[i]);
                    assert(full[i + 1] == prefix[i + 1]);
                } else {
                    assert(full[i] == w);
                    assert(full[i + 1] == v);
                }
            };
            assert(spec_is_path(edges, full, u, v));
        }
    }

    /// Characterize `spec_reachable(edges, u, v)` as direct edge OR transitive path through some `w`.
    proof fn lemma_reachable_iff_edge_or_transitive(edges: Seq<(usize, usize)>, u: int, v: int)
        ensures
            spec_reachable(edges, u, v) <==> (
                u < v && (spec_has_edge(edges, u, v) || spec_is_transitive_edge(edges, u, v))
            ),
    {
        if spec_reachable(edges, u, v) {
            lemma_reachable_to_edge_or_transitive(edges, u, v);
        }
        if u < v && (spec_has_edge(edges, u, v) || spec_is_transitive_edge(edges, u, v)) {
            lemma_edge_or_transitive_to_reachable(edges, u, v);
        }
    }

    /// Prove that reachability along reduced (`Dependency`) edges is transitive.
    proof fn lemma_reduced_reachable_transitive(
        edges: Seq<(usize, usize)>,
        a: int,
        b: int,
        c: int,
    )
        requires
            spec_reduced_reachable(edges, a, b),
            spec_reduced_reachable(edges, b, c),
        ensures
            spec_reduced_reachable(edges, a, c),
    {
        let p1 = choose|path: Seq<int>| #[trigger] spec_is_reduced_path(edges, path, a, b);
        let p2 = choose|path: Seq<int>| #[trigger] spec_is_reduced_path(edges, path, b, c);
        let combined = p1 + p2.subrange(1, p2.len() as int);
        assert forall|i: int| 0 <= i && i < combined.len() - 1 implies (
            #[trigger] combined[i] < combined[i + 1]
            && spec_has_reduced_edge(edges, combined[i], combined[i + 1])
        ) by {
            if i < p1.len() - 1 {
                assert(combined[i] == p1[i]);
                assert(combined[i + 1] == p1[i + 1]);
            } else if i == p1.len() - 1 {
                assert(combined[i] == p1[p1.len() - 1]);
                assert(combined[i] == p2[0]);
                assert(combined[i + 1] == p2[1]);
            } else {
                let j = i - (p1.len() - 1);
                assert(combined[i] == p2[j]);
                assert(combined[i + 1] == p2[j + 1]);
            }
        };
        assert(spec_is_reduced_path(edges, combined, a, c));
    }

    /// Prove that reduced (`Dependency`-only) reachability implies full reachability.
    proof fn lemma_reduced_reachable_implies_reachable(
        edges: Seq<(usize, usize)>,
        u: int,
        v: int,
    )
        requires
            spec_reduced_reachable(edges, u, v),
        ensures
            spec_reachable(edges, u, v),
    {
        let path = choose|path: Seq<int>| #[trigger] spec_is_reduced_path(edges, path, u, v);
        assert forall|i: int| 0 <= i && i < path.len() - 1 implies (
            #[trigger] path[i] < path[i + 1]
            && spec_has_edge(edges, path[i], path[i + 1])
        ) by {
            assert(spec_has_reduced_edge(edges, path[i], path[i + 1]));
        };
        assert(spec_is_path(edges, path, u, v));
    }

    /// Prove that full reachability implies reduced (`Dependency`-only) reachability.
    proof fn lemma_reachable_implies_reduced_reachable(
        edges: Seq<(usize, usize)>,
        u: int,
        v: int,
    )
        requires
            spec_reachable(edges, u, v),
        ensures
            spec_reduced_reachable(edges, u, v),
        decreases (if v > u { v - u } else { 0 }),
    {
        lemma_reachable_iff_edge_or_transitive(edges, u, v);
        if spec_is_transitive_edge(edges, u, v) {
            let w = choose|w: int|
                u < w && w < v
                && #[trigger] spec_reachable(edges, u, w)
                && spec_has_edge(edges, w, v);
            lemma_reachable_implies_reduced_reachable(edges, u, w);
            lemma_reachable_iff_edge_or_transitive(edges, w, v);
            lemma_reachable_implies_reduced_reachable(edges, w, v);
            lemma_reduced_reachable_transitive(edges, u, w, v);
        } else {
            assert(spec_has_reduced_edge(edges, u, v));
            let path = vstd::prelude::seq![u, v];
            assert(path.len() == 2);
            assert(path[0] == u && path[1] == v);
            assert forall|i: int| 0 <= i && i < path.len() - 1 implies (
                #[trigger] path[i] < path[i + 1]
                && spec_has_reduced_edge(edges, path[i], path[i + 1])
            ) by {
                assert(i == 0);
            };
            assert(spec_is_reduced_path(edges, path, u, v));
        }
    }

    /// Prove that transitive reduction preserves exact causal reachability and
    /// ancestor-data coverage: `u ->+ v` holds in `edges` if and only if `u ->+ v`
    /// holds using only non-transitive `PortKind::Dependency` edges.
    pub proof fn lemma_transitive_reduction_preserves_reachability(
        edges: Seq<(usize, usize)>,
        u: int,
        v: int,
    )
        ensures
            spec_reachable(edges, u, v) <==> spec_reduced_reachable(edges, u, v),
    {
        if spec_reduced_reachable(edges, u, v) {
            lemma_reduced_reachable_implies_reachable(edges, u, v);
        }
        if spec_reachable(edges, u, v) {
            lemma_reachable_implies_reduced_reachable(edges, u, v);
        }
    }

    /// Find the maximum-index direct predecessor of `v` strictly below `bound`.
    proof fn lemma_max_predecessor(
        edges: Seq<(usize, usize)>,
        v: int,
        u_witness: int,
        bound: int,
    ) -> (u_max: int)
        requires
            0 <= u_witness && u_witness < bound && bound <= v,
            spec_has_edge(edges, u_witness, v),
        ensures
            0 <= u_max && u_max < bound,
            spec_has_edge(edges, u_max, v),
            forall|w: int| u_max < w && w < bound ==> !#[trigger] spec_has_edge(edges, w, v),
        decreases bound,
    {
        if spec_has_edge(edges, bound - 1, v) {
            bound - 1
        } else {
            assert(u_witness < bound - 1);
            lemma_max_predecessor(edges, v, u_witness, bound - 1)
        }
    }

    /// Prove that every task `v` with at least one incoming dependency retains at
    /// least one non-transitive `PortKind::Dependency` incoming edge.
    pub proof fn lemma_nonempty_dependencies_keep_dependency_port(
        edges: Seq<(usize, usize)>,
        u: int,
        v: int,
    )
        requires
            0 <= u && u < v,
            spec_has_edge(edges, u, v),
        ensures
            exists|u_dep: int|
                0 <= u_dep && u_dep < v
                && #[trigger] spec_has_reduced_edge(edges, u_dep, v),
    {
        let u_max = lemma_max_predecessor(edges, v, u, v);
        if spec_is_transitive_edge(edges, u_max, v) {
            let w = choose|w: int|
                u_max < w && w < v
                && #[trigger] spec_reachable(edges, u_max, w)
                && spec_has_edge(edges, w, v);
            assert(!spec_has_edge(edges, w, v));
        }
        assert(spec_has_reduced_edge(edges, u_max, v));
    }

    /// Scan `edges` for directed edge `(u, v)`.
    fn contains_edge(edges: &[(usize, usize)], u: usize, v: usize) -> (out: bool)
        ensures
            out <==> spec_has_edge(edges@, u as int, v as int),
    {
        let mut k: usize = 0;
        while k < edges.len()
            invariant
                k <= edges@.len(),
                forall|j: int|
                    0 <= j < k ==> !((#[trigger] edges@[j]).0 == u && edges@[j].1 == v),
            decreases edges@.len() - k,
        {
            let (src, dst) = edges[k];
            if src == u && dst == v {
                proof {
                    assert(edges@[k as int].0 as int == u as int && edges@[k as int].1 as int == v as int);
                }
                return true;
            }
            k += 1;
        }
        false
    }

    /// Build the lower-triangular incoming adjacency table `adj_in[v][u]` (`u < v`, `u -> v`)
    /// for a strictly topological DAG on `0..node_count`.
    fn build_incoming_adjacency(
        node_count: usize,
        edges: &[(usize, usize)],
    ) -> (out: Vec<Vec<bool>>)
        requires
            node_count <= PETRI_MAX_TRANSITIONS,
            spec_edges_strictly_topological(node_count, edges@),
        ensures
            out@.len() == node_count,
            forall|v: int| 0 <= v < node_count ==> (#[trigger] out@[v])@.len() == v,
            forall|v: int, u: int|
                0 <= v < node_count && 0 <= u < v
                    ==> ((#[trigger] out@[v]@[u]) <==> spec_has_edge(edges@, u, v)),
    {
        let mut adj_in: Vec<Vec<bool>> = Vec::with_capacity(node_count);
        let mut v: usize = 0;
        while v < node_count
            invariant
                v <= node_count <= PETRI_MAX_TRANSITIONS,
                spec_edges_strictly_topological(node_count, edges@),
                adj_in@.len() == v,
                forall|rv: int| 0 <= rv < v ==> (#[trigger] adj_in@[rv])@.len() == rv,
                forall|rv: int, u: int|
                    0 <= rv < v && 0 <= u < rv
                        ==> ((#[trigger] adj_in@[rv]@[u]) <==> spec_has_edge(edges@, u, rv)),
            decreases node_count - v,
        {
            let mut row: Vec<bool> = Vec::with_capacity(v);
            let mut u: usize = 0;
            while u < v
                invariant
                    u <= v && v < node_count <= PETRI_MAX_TRANSITIONS,
                    row@.len() == u,
                    forall|x: int|
                        0 <= x < u ==> ((#[trigger] row@[x]) <==> spec_has_edge(edges@, x, v as int)),
                decreases v - u,
            {
                row.push(contains_edge(edges, u, v));
                u += 1;
            }
            adj_in.push(row);
            v += 1;
        }
        adj_in
    }

    /// Specification predicate: `true` when task `dst` receives at least one
    /// `PortKind::Dependency` incoming edge in `(edges, ports)`.
    pub open spec fn spec_has_dependency_port_for(
        edges: Seq<(usize, usize)>,
        ports: Seq<PortKind>,
        dst: usize,
    ) -> bool {
        exists|m: int|
            0 <= m < edges.len()
            && m < ports.len()
            && edges[m].1 == dst
            && #[trigger] ports[m] == PortKind::Dependency
    }

    /// Classify every dependency edge in a topologically ordered `TaskGraph` as
    /// `PortKind::Control` when transitively redundant (`u ->+ w -> v`) or
    /// `PortKind::Dependency` when non-transitive.
    ///
    /// Returns `None` when `node_count > PETRI_MAX_TRANSITIONS` or any edge `(u, v)`
    /// violates strict topological order `u < v < node_count`.
    #[must_use]
    pub fn classify_dependency_ports(
        node_count: usize,
        edges: &[(usize, usize)],
    ) -> (out: Option<Vec<PortKind>>)
        ensures
            out.is_some() <==> (
                node_count <= PETRI_MAX_TRANSITIONS
                && spec_edges_strictly_topological(node_count, edges@)
            ),
            out matches Some(ports) ==> ports@.len() == edges@.len(),
            out matches Some(ports) ==> (forall|k: int|
                0 <= k < edges@.len() ==> (
                    (#[trigger] ports@[k] == PortKind::Control
                        <==> spec_is_transitive_edge(edges@, edges@[k].0 as int, edges@[k].1 as int))
                    && (ports@[k] == PortKind::Dependency
                        <==> !spec_is_transitive_edge(edges@, edges@[k].0 as int, edges@[k].1 as int))
                )),
            out matches Some(ports) ==> (forall|k: int|
                0 <= k < edges@.len()
                    ==> spec_has_dependency_port_for(edges@, ports@, (#[trigger] edges@[k]).1)),
            out matches Some(_) ==> (forall|u: int, v: int|
                #![trigger spec_reachable(edges@, u, v)]
                0 <= u && u < v && v < node_count
                    ==> (spec_reachable(edges@, u, v)
                        <==> spec_reduced_reachable(edges@, u, v))),
    {
        if node_count > PETRI_MAX_TRANSITIONS {
            return None;
        }
        let mut check_idx: usize = 0;
        while check_idx < edges.len()
            invariant
                check_idx <= edges@.len(),
                node_count <= PETRI_MAX_TRANSITIONS,
                forall|k: int|
                    0 <= k < check_idx ==> (
                        (#[trigger] edges@[k]).0 < edges@[k].1
                        && edges@[k].1 < node_count
                    ),
            decreases edges@.len() - check_idx,
        {
            let (u, v) = edges[check_idx];
            if u >= v || v >= node_count {
                return None;
            }
            check_idx += 1;
        }

        let adj_in = build_incoming_adjacency(node_count, edges);
        let mut reach_in: Vec<Vec<bool>> = Vec::with_capacity(node_count);
        let mut trans_in: Vec<Vec<bool>> = Vec::with_capacity(node_count);

        let mut v: usize = 0;
        while v < node_count
            invariant
                v <= node_count <= PETRI_MAX_TRANSITIONS,
                spec_edges_strictly_topological(node_count, edges@),
                adj_in@.len() == node_count,
                forall|rv: int| 0 <= rv < node_count ==> (#[trigger] adj_in@[rv])@.len() == rv,
                forall|rv: int, u: int|
                    0 <= rv < node_count && 0 <= u < rv
                        ==> ((#[trigger] adj_in@[rv]@[u]) <==> spec_has_edge(edges@, u, rv)),
                reach_in@.len() == v,
                trans_in@.len() == v,
                forall|rv: int| 0 <= rv < v ==> (#[trigger] reach_in@[rv])@.len() == rv,
                forall|rv: int| 0 <= rv < v ==> (#[trigger] trans_in@[rv])@.len() == rv,
                forall|rv: int, u: int|
                    0 <= rv < v && 0 <= u < rv
                        ==> ((#[trigger] reach_in@[rv]@[u]) <==> spec_reachable(edges@, u, rv)),
                forall|rv: int, u: int|
                    0 <= rv < v && 0 <= u < rv
                        ==> ((#[trigger] trans_in@[rv]@[u]) <==> spec_is_transitive_edge(edges@, u, rv)),
            decreases node_count - v,
        {
            let mut reach_row: Vec<bool> = Vec::with_capacity(v);
            let mut trans_row: Vec<bool> = Vec::with_capacity(v);
            let mut u: usize = 0;
            while u < v
                invariant
                    u <= v && v < node_count <= PETRI_MAX_TRANSITIONS,
                    spec_edges_strictly_topological(node_count, edges@),
                    adj_in@.len() == node_count,
                    forall|rv: int| 0 <= rv < node_count ==> (#[trigger] adj_in@[rv])@.len() == rv,
                    forall|rv: int, x: int|
                        0 <= rv < node_count && 0 <= x < rv
                            ==> ((#[trigger] adj_in@[rv]@[x]) <==> spec_has_edge(edges@, x, rv)),
                    reach_in@.len() == v,
                    forall|rv: int| 0 <= rv < v ==> (#[trigger] reach_in@[rv])@.len() == rv,
                    forall|rv: int, x: int|
                        0 <= rv < v && 0 <= x < rv
                            ==> ((#[trigger] reach_in@[rv]@[x]) <==> spec_reachable(edges@, x, rv)),
                    reach_row@.len() == u,
                    trans_row@.len() == u,
                    forall|x: int|
                        0 <= x < u ==> ((#[trigger] reach_row@[x]) <==> spec_reachable(edges@, x, v as int)),
                    forall|x: int|
                        0 <= x < u ==> ((#[trigger] trans_row@[x]) <==> spec_is_transitive_edge(edges@, x, v as int)),
                decreases v - u,
            {
                let mut is_trans = false;
                let mut w: usize = u + 1;
                while w < v && !is_trans
                    invariant
                        u < w && w <= v && v < node_count <= PETRI_MAX_TRANSITIONS,
                        adj_in@.len() == node_count,
                        forall|rv: int| 0 <= rv < node_count ==> (#[trigger] adj_in@[rv])@.len() == rv,
                        forall|rv: int, x: int|
                            0 <= rv < node_count && 0 <= x < rv
                                ==> ((#[trigger] adj_in@[rv]@[x]) <==> spec_has_edge(edges@, x, rv)),
                        reach_in@.len() == v,
                        forall|rv: int| 0 <= rv < v ==> (#[trigger] reach_in@[rv])@.len() == rv,
                        forall|rv: int, x: int|
                            0 <= rv < v && 0 <= x < rv
                                ==> ((#[trigger] reach_in@[rv]@[x]) <==> spec_reachable(edges@, x, rv)),
                        is_trans ==> spec_is_transitive_edge(edges@, u as int, v as int),
                        !is_trans ==> (forall|mid: int|
                            u < mid && mid < w ==> !(#[trigger] spec_reachable(edges@, u as int, mid)
                                && spec_has_edge(edges@, mid, v as int))),
                    decreases v - w,
                {
                    if reach_in[w][u] && adj_in[v][w] {
                        is_trans = true;
                    }
                    w += 1;
                }
                trans_row.push(is_trans);
                reach_row.push(adj_in[v][u] || is_trans);
                proof {
                    lemma_reachable_iff_edge_or_transitive(edges@, u as int, v as int);
                }
                u += 1;
            }
            reach_in.push(reach_row);
            trans_in.push(trans_row);
            v += 1;
        }

        let mut ports: Vec<PortKind> = Vec::with_capacity(edges.len());
        let mut p_idx: usize = 0;
        while p_idx < edges.len()
            invariant
                p_idx <= edges@.len(),
                node_count <= PETRI_MAX_TRANSITIONS,
                spec_edges_strictly_topological(node_count, edges@),
                trans_in@.len() == node_count,
                forall|rv: int| 0 <= rv < node_count ==> (#[trigger] trans_in@[rv])@.len() == rv,
                forall|rv: int, u: int|
                    0 <= rv < node_count && 0 <= u < rv
                        ==> ((#[trigger] trans_in@[rv]@[u]) <==> spec_is_transitive_edge(edges@, u, rv)),
                ports@.len() == p_idx,
                forall|k: int|
                    0 <= k < p_idx ==> (
                        (#[trigger] ports@[k] == PortKind::Control
                            <==> spec_is_transitive_edge(edges@, edges@[k].0 as int, edges@[k].1 as int))
                        && (ports@[k] == PortKind::Dependency
                            <==> !spec_is_transitive_edge(edges@, edges@[k].0 as int, edges@[k].1 as int))
                    ),
            decreases edges@.len() - p_idx,
        {
            let (u, dst) = edges[p_idx];
            if trans_in[dst][u] {
                ports.push(PortKind::Control);
            } else {
                ports.push(PortKind::Dependency);
            }
            p_idx += 1;
        }

        proof {
            assert forall|k: int|
                0 <= k < edges@.len()
                implies spec_has_dependency_port_for(edges@, ports@, (#[trigger] edges@[k]).1) by {
                let uk = edges@[k].0 as int;
                let vk = edges@[k].1 as int;
                assert(spec_has_edge(edges@, uk, vk));
                lemma_nonempty_dependencies_keep_dependency_port(edges@, uk, vk);
                let u_dep = choose|u_dep: int|
                    0 <= u_dep && u_dep < vk
                    && #[trigger] spec_has_reduced_edge(edges@, u_dep, vk);
                let m = choose|m: int|
                    0 <= m < edges@.len()
                    && (#[trigger] edges@[m]).0 as int == u_dep
                    && edges@[m].1 as int == vk;
                assert(edges@[m].1 == edges@[k].1);
                assert(!spec_is_transitive_edge(edges@, edges@[m].0 as int, edges@[m].1 as int));
                assert(ports@[m] == PortKind::Dependency);
            };
            assert forall|u: int, v: int|
                #![trigger spec_reachable(edges@, u, v)]
                0 <= u && u < v && v < node_count
                implies (spec_reachable(edges@, u, v)
                    <==> spec_reduced_reachable(edges@, u, v)) by {
                lemma_transitive_reduction_preserves_reachability(edges@, u, v);
            };
        }

        Some(ports)
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use symbiote_petri::PortKind;

    use super::{
        CompiledBudget, CompiledBudgetError, PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES,
        PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS, PLAN_FIRST_TASK_CAP, PlanTopology,
        classify_dependency_ports, compiled_net_budget, is_topologically_ordered,
        task_capability_raw,
    };

    mod plan_topology {
        use super::*;

        #[test]
        fn validates_bounds_and_exposes_getters() {
            assert_eq!(
                PlanTopology::try_new(0, 0, 0, 0, 0, 0).map(|t| (
                    *t.tasks(),
                    *t.edges(),
                    *t.roots(),
                    *t.leaves(),
                    *t.max_in_degree(),
                    *t.max_out_degree(),
                )),
                Ok((0, 0, 0, 0, 0, 0))
            );
            assert_eq!(
                PlanTopology::try_new(7, 6, 3, 3, 3, 3).map(|t| (
                    *t.tasks(),
                    *t.edges(),
                    *t.roots(),
                    *t.leaves(),
                    *t.max_in_degree(),
                    *t.max_out_degree(),
                )),
                Ok((7, 6, 3, 3, 3, 3))
            );
            assert!(PlanTopology::try_new(1025, 0, 0, 0, 0, 0).is_err());
            assert!(PlanTopology::try_new(1, 65537, 1, 1, 0, 0).is_err());
            assert!(CompiledBudget::try_new(1, 1, 0, 0).is_err());
        }

        #[test]
        fn rejects_structurally_inconsistent_dag_topologies_at_construction() {
            let inconsistent = [
                // Empty tasks with any non-zero count.
                (0, 1, 0, 0, 0, 0),
                (0, 0, 1, 0, 0, 0),
                (0, 0, 0, 1, 0, 0),
                (0, 0, 0, 0, 1, 0),
                (0, 0, 0, 0, 0, 1),
                // Edgeless non-empty graph must have roots == tasks, leaves == tasks, degrees == 0.
                (2, 0, 1, 1, 0, 0),
                (2, 0, 2, 1, 0, 0),
                (2, 0, 2, 2, 1, 0),
                (2, 0, 2, 2, 0, 1),
                // Non-empty graph with edges: root/leaf bounds.
                (3, 2, 0, 1, 1, 1),
                (3, 2, 3, 1, 1, 1),
                (3, 2, 1, 0, 1, 1),
                (3, 2, 1, 3, 1, 1),
                // Non-empty graph with edges: degree bounds.
                (3, 2, 1, 1, 0, 1),
                (3, 2, 1, 1, 3, 1),
                (3, 1, 2, 2, 2, 1),
                (3, 2, 1, 1, 1, 0),
                (3, 2, 1, 1, 1, 3),
                (3, 1, 2, 2, 1, 2),
                // Edge count vs non-root/non-leaf degree capacity.
                (4, 2, 1, 1, 2, 2),
                (4, 3, 2, 1, 1, 3),
                (4, 2, 2, 1, 2, 2),
                (4, 3, 1, 2, 3, 1),
                // Exceeding simple-DAG maximum `tasks * (tasks - 1) / 2`.
                (3, 4, 1, 1, 2, 2),
                (4, 7, 1, 1, 3, 3),
                (20, 191, 1, 1, 19, 19),
                (20, 255, 1, 1, 19, 19),
                (64, 2017, 1, 1, 63, 63),
                // Exceeding root/leaf-refined simple-DAG bounds (including roots + leaves > tasks).
                (4, 3, 1, 3, 3, 3),
                (4, 3, 3, 1, 3, 3),
                (4, 2, 3, 3, 2, 2),
                (4, 2, 3, 3, 1, 1),
                (5, 9, 2, 2, 3, 3),
                (3, 2, 2, 2, 1, 1),
                (4, 3, 3, 2, 2, 2),
                (5, 3, 4, 3, 2, 1),
                (6, 5, 4, 4, 2, 2),
                // Exceeding degree-excess bounds `max_deg - 1 <= edges - (tasks - roots|leaves)`.
                (3, 2, 1, 1, 2, 1),
                (3, 2, 1, 1, 1, 2),
                (4, 2, 2, 2, 1, 2),
                (5, 3, 3, 3, 1, 2),
                (6, 4, 4, 4, 1, 2),
            ];
            for (tasks, edges, roots, leaves, max_in, max_out) in inconsistent {
                assert!(
                    PlanTopology::try_new(tasks, edges, roots, leaves, max_in, max_out).is_err()
                );
            }
        }

        #[test]
        fn accepts_exact_simple_dag_edge_maximum_and_rejects_max_plus_one() {
            for tasks in [2usize, 3, 4, 20, 64] {
                let max_edges = tasks * (tasks - 1) / 2;
                let max_deg = tasks - 1;
                assert!(
                    PlanTopology::try_new(tasks, max_edges, 1, 1, max_deg, max_deg).is_ok(),
                    "expected valid complete simple DAG for tasks={tasks}, edges={max_edges}"
                );
                assert!(
                    PlanTopology::try_new(tasks, max_edges + 1, 1, 1, max_deg, max_deg).is_err(),
                    "expected rejection for tasks={tasks}, edges={}",
                    max_edges + 1
                );
            }
            // Valid tight root/leaf-refined shapes: `roots + leaves <= tasks` and `roots + leaves > tasks`.
            assert!(PlanTopology::try_new(5, 8, 2, 2, 3, 3).is_ok());
            assert!(PlanTopology::try_new(4, 1, 3, 3, 1, 1).is_ok());
            assert!(PlanTopology::try_new(3, 1, 2, 2, 1, 1).is_ok());
            assert!(PlanTopology::try_new(4, 2, 3, 2, 2, 1).is_ok());
            assert!(PlanTopology::try_new(5, 2, 4, 3, 2, 1).is_ok());
            assert!(PlanTopology::try_new(6, 4, 4, 4, 2, 2).is_ok());
        }
    }

    mod compiled_budget {
        use super::*;

        mod try_new {
            use super::*;

            #[test]
            fn accepts_budgets_with_at_least_one_task_and_rejects_missing_task() {
                for (places, transitions, fork, join) in [
                    (2, 1, 0, 0),
                    (3, 2, 0, 0),
                    (5, 3, 0, 0),
                    (6, 4, 1, 0),
                    (9, 5, 1, 0),
                    (6, 4, 0, 1),
                    (6, 4, 1, 1),
                    (8, 5, 1, 1),
                    (10, 6, 1, 1),
                    (1024, 1022, 1, 1),
                ] {
                    let budget = CompiledBudget::try_new(places, transitions, fork, join);
                    assert_eq!(
                        budget.map(|b| (
                            *b.places(),
                            *b.transitions(),
                            *b.fork_transitions(),
                            *b.join_transitions(),
                            b.has_fork(),
                            b.has_join(),
                        )),
                        Ok((places, transitions, fork, join, fork == 1, join == 1))
                    );
                }

                for (places, transitions, fork, join) in
                    [(2, 1, 1, 0), (2, 1, 0, 1), (2, 1, 1, 1), (2, 2, 1, 1)]
                {
                    assert_eq!(
                        CompiledBudget::try_new(places, transitions, fork, join),
                        Err(CompiledBudgetError::MissingTask)
                    );
                }

                for (places, transitions, fork, join) in [
                    (2, 2, 0, 0),
                    (3, 1, 0, 0),
                    (4, 2, 0, 0),
                    (6, 3, 0, 0),
                    (3, 3, 0, 0),
                    (2, 2, 1, 0),
                    (2, 2, 0, 1),
                    (2, 3, 1, 1),
                    (5, 4, 1, 0),
                    (7, 4, 1, 0),
                    (10, 5, 1, 0),
                    (5, 4, 0, 1),
                    (7, 4, 0, 1),
                    (5, 4, 1, 1),
                    (7, 4, 1, 1),
                    (9, 5, 1, 1),
                    (11, 6, 1, 1),
                    (6, 3, 1, 0),
                    (6, 3, 0, 1),
                    (6, 3, 1, 1),
                ] {
                    assert_eq!(
                        CompiledBudget::try_new(places, transitions, fork, join),
                        Err(CompiledBudgetError::InconsistentCounts)
                    );
                }

                assert!(CompiledBudget::try_new(1, 1, 0, 0).is_err());
                assert!(CompiledBudget::try_new(1025, 1, 0, 0).is_err());
                assert!(CompiledBudget::try_new(2, 0, 0, 0).is_err());
                assert!(CompiledBudget::try_new(2, 1025, 0, 0).is_err());
                assert!(CompiledBudget::try_new(2, 4, 2, 0).is_err());
                assert!(CompiledBudget::try_new(2, 4, 0, 2).is_err());
            }

            #[cfg(feature = "serde")]
            #[test]
            fn serde_round_trips_valid_budgets_and_rejects_missing_task() {
                // Include tight-boundary valid JSON fixtures across all four (fork, join) modes.
                for (places, transitions, fork, join) in
                    [(2, 1, 0, 0), (3, 2, 0, 0), (6, 4, 1, 0), (6, 4, 0, 1), (6, 4, 1, 1)]
                {
                    let raw = alloc::format!(
                        r#"{{"places":{places},"transitions":{transitions},"fork_transitions":{fork},"join_transitions":{join}}}"#
                    );
                    let decoded = serde_json::from_str::<CompiledBudget>(&raw);
                    let expected = CompiledBudget::try_new(places, transitions, fork, join);
                    assert!(expected.is_ok());
                    assert_eq!(decoded.ok(), expected.ok());
                    if let Ok(budget) = expected {
                        assert_eq!(*budget.places(), places);
                        assert_eq!(*budget.transitions(), transitions);
                        assert_eq!(*budget.fork_transitions(), fork);
                        assert_eq!(*budget.join_transitions(), join);
                        let encoded = serde_json::to_string(&budget);
                        assert!(encoded.is_ok());
                        if let Ok(json) = encoded {
                            assert_eq!(
                                serde_json::from_str::<CompiledBudget>(&json).ok(),
                                Some(budget)
                            );
                        }
                    }
                }

                for (places, transitions, fork, join) in [
                    (2, 1, 1, 0),
                    (2, 1, 0, 1),
                    (2, 1, 1, 1),
                    (2, 2, 1, 1),
                    (2, 2, 1, 0),
                    (2, 3, 1, 1),
                    (3, 1, 0, 0),
                    (3, 3, 0, 0),
                    (5, 4, 1, 1),
                    (7, 4, 1, 1),
                ] {
                    let raw = alloc::format!(
                        r#"{{"places":{places},"transitions":{transitions},"fork_transitions":{fork},"join_transitions":{join}}}"#
                    );
                    assert!(serde_json::from_str::<CompiledBudget>(&raw).is_err());
                }
            }
        }
    }

    mod compiled_net_budget_tests {
        use super::*;

        #[test]
        fn computes_exact_counts_for_single_diamond_and_multi_root_shapes() {
            let single = PlanTopology::try_new(1, 0, 1, 1, 0, 0);
            assert_eq!(
                single.ok().and_then(compiled_net_budget).map(|b| (
                    *b.places(),
                    *b.transitions(),
                    *b.fork_transitions(),
                    *b.join_transitions(),
                    b.has_fork(),
                    b.has_join(),
                )),
                Some((2, 1, 0, 0, false, false))
            );

            let diamond = PlanTopology::try_new(4, 4, 1, 1, 2, 2);
            assert_eq!(
                diamond.ok().and_then(compiled_net_budget).map(|b| (
                    *b.places(),
                    *b.transitions(),
                    b.has_fork(),
                    b.has_join(),
                )),
                Some((6, 4, false, false))
            );

            let runnable = PlanTopology::try_new(7, 6, 3, 3, 3, 3);
            assert_eq!(
                runnable.ok().and_then(compiled_net_budget).map(|b| (
                    *b.places(),
                    *b.transitions(),
                    *b.fork_transitions(),
                    *b.join_transitions(),
                    b.has_fork(),
                    b.has_join(),
                )),
                Some((14, 9, 1, 1, true, true))
            );
        }

        #[test]
        fn rejects_empty_and_oversized_topologies() {
            let valid_but_uncompilable = [
                // Empty DAG.
                (0, 0, 0, 0, 0, 0),
                // Edges exceed PETRI_MAX_PLACES (47 * 46 / 2 = 1081 >= 1025).
                (47, PETRI_MAX_PLACES + 1, 1, 1, 46, 46),
                // max_in_degree exceeds PETRI_MAX_INPUT_PORTS.
                (
                    PETRI_MAX_INPUT_PORTS + 2,
                    PETRI_MAX_INPUT_PORTS + 1,
                    PETRI_MAX_INPUT_PORTS + 1,
                    1,
                    PETRI_MAX_INPUT_PORTS + 1,
                    1,
                ),
                // max_out_degree exceeds PETRI_MAX_OUTPUT_PLACES.
                (
                    PETRI_MAX_OUTPUT_PLACES + 2,
                    PETRI_MAX_OUTPUT_PLACES + 1,
                    1,
                    PETRI_MAX_OUTPUT_PLACES + 1,
                    1,
                    PETRI_MAX_OUTPUT_PLACES + 1,
                ),
                // Synthetic PlanFork output places exceed PETRI_MAX_OUTPUT_PLACES.
                (
                    PETRI_MAX_OUTPUT_PLACES + 1,
                    0,
                    PETRI_MAX_OUTPUT_PLACES + 1,
                    PETRI_MAX_OUTPUT_PLACES + 1,
                    0,
                    0,
                ),
                // Synthetic PlanJoin input ports exceed PETRI_MAX_INPUT_PORTS (with roots <= 64 and degrees <= 64).
                (
                    PETRI_MAX_INPUT_PORTS + 3,
                    PETRI_MAX_INPUT_PORTS + 1,
                    2,
                    PETRI_MAX_INPUT_PORTS + 1,
                    1,
                    33,
                ),
                // Tasks + synthetic fork/join transitions exceed PETRI_MAX_TRANSITIONS.
                (PETRI_MAX_TRANSITIONS, PETRI_MAX_TRANSITIONS - 2, 2, 2, 1, 1),
                // 2 + edges exceeds PETRI_MAX_PLACES (46 * 45 / 2 = 1035 >= 1023).
                (46, PETRI_MAX_PLACES - 1, 1, 1, 45, 45),
            ];
            for (tasks, edges, roots, leaves, max_in, max_out) in valid_but_uncompilable {
                let topo = PlanTopology::try_new(tasks, edges, roots, leaves, max_in, max_out);
                assert!(
                    topo.is_ok(),
                    "expected valid topology for ({tasks}, {edges}, {roots}, {leaves}, {max_in}, {max_out})"
                );
                assert_eq!(topo.ok().and_then(compiled_net_budget), None);
            }
        }
    }

    mod task_capability_raw_tests {
        use super::*;

        #[test]
        fn maps_in_range_indices_and_rejects_overflow() {
            assert_eq!(task_capability_raw(0), Some(PLAN_FIRST_TASK_CAP));
            assert_eq!(
                task_capability_raw(PETRI_MAX_TRANSITIONS - 1),
                Some(PLAN_FIRST_TASK_CAP + 1023)
            );
            assert_eq!(task_capability_raw(PETRI_MAX_TRANSITIONS), None);
            assert_eq!(task_capability_raw(usize::MAX), None);
        }
    }

    mod is_topologically_ordered_tests {
        use super::*;

        #[test]
        fn accepts_valid_order_and_rejects_backward_or_oob_edges() {
            let pos = [0usize, 1, 2, 3];
            assert!(is_topologically_ordered(&pos, &[(0, 1), (0, 2), (1, 3), (2, 3)]));
            assert!(is_topologically_ordered(&pos, &[]));
            assert!(!is_topologically_ordered(&pos, &[(2, 1)]));
            assert!(!is_topologically_ordered(&pos, &[(1, 1)]));
            assert!(!is_topologically_ordered(&pos, &[(4, 1)]));
            assert!(!is_topologically_ordered(&pos, &[(0, 4)]));
        }
    }

    mod classify_dependency_ports {
        use super::*;

        #[test]
        fn classifies_transitive_edges_as_control_and_keeps_non_transitive_dependencies() {
            // Empty DAG and edgeless DAG.
            assert_eq!(classify_dependency_ports(0, &[]), Some(vec![]));
            assert_eq!(classify_dependency_ports(3, &[]), Some(vec![]));

            // Triangle: 0->1, 1->2, 0->2 -> (0, 2) is transitive Control, others Dependency.
            assert_eq!(
                classify_dependency_ports(3, &[(0, 1), (1, 2), (0, 2)]),
                Some(vec![PortKind::Dependency, PortKind::Dependency, PortKind::Control])
            );

            // Diamond with transitive shortcut: 0->1, 0->2, 1->3, 2->3, 0->3.
            assert_eq!(
                classify_dependency_ports(4, &[(0, 1), (0, 2), (1, 3), (2, 3), (0, 3)]),
                Some(vec![
                    PortKind::Dependency,
                    PortKind::Dependency,
                    PortKind::Dependency,
                    PortKind::Dependency,
                    PortKind::Control,
                ])
            );

            // Overlapping non-transitive diamond: 0->1, 0->2, 1->3, 2->3, 2->4, 3->5, 4->5.
            // None of these edges are transitive!
            let overlap = [(0, 1), (0, 2), (1, 3), (2, 3), (2, 4), (3, 5), (4, 5)];
            assert_eq!(
                classify_dependency_ports(6, &overlap),
                Some(vec![PortKind::Dependency; overlap.len()])
            );

            // Longer multi-hop chain shortcut: 0->1, 1->2, 2->3, 0->3, 1->3.
            assert_eq!(
                classify_dependency_ports(4, &[(0, 1), (1, 2), (2, 3), (0, 3), (1, 3)]),
                Some(vec![
                    PortKind::Dependency,
                    PortKind::Dependency,
                    PortKind::Dependency,
                    PortKind::Control,
                    PortKind::Control,
                ])
            );

            // Boundary rejections: node_count > PETRI_MAX_TRANSITIONS, backward/self/oob edges.
            assert_eq!(classify_dependency_ports(PETRI_MAX_TRANSITIONS + 1, &[]), None);
            assert_eq!(classify_dependency_ports(3, &[(1, 1)]), None);
            assert_eq!(classify_dependency_ports(3, &[(2, 1)]), None);
            assert_eq!(classify_dependency_ports(3, &[(0, 3)]), None);
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::vec;
    use alloc::vec::Vec;
    use proptest::prelude::*;
    use symbiote_petri::PortKind;

    use super::{
        CompiledBudget, CompiledBudgetError, PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES,
        PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS, PlanTopology, classify_dependency_ports,
        compiled_net_budget, task_capability_raw,
    };

    mod compiled_budget {
        use super::*;

        mod try_new {
            use super::*;

            fn expected_counts_ok(
                places: usize,
                transitions: usize,
                fork: usize,
                join: usize,
            ) -> bool {
                if fork == 0 && join == 0 {
                    transitions >= 1
                        && places > transitions
                        && places <= 2 + transitions * (transitions - 1) / 2
                } else if fork <= 1 && join <= 1 && transitions >= 4 && places >= transitions + 2 {
                    let max_places = if fork == 1 && join == 1 {
                        let tasks = transitions - 2;
                        if tasks <= 3 { 2 + 2 * tasks } else { 4 + tasks * (tasks - 1) / 2 }
                    } else {
                        let tasks = transitions - 1;
                        3 + tasks * (tasks - 1) / 2
                    };
                    places <= max_places
                } else {
                    false
                }
            }

            proptest! {
                #[test]
                fn matches_bounds_and_requires_task_transition(
                    places in prop_oneof![0usize..=16, (PETRI_MAX_PLACES - 8)..=(PETRI_MAX_PLACES + 4)],
                    transitions in prop_oneof![0usize..=8, (PETRI_MAX_TRANSITIONS - 8)..=(PETRI_MAX_TRANSITIONS + 4)],
                    fork in 0usize..=3,
                    join in 0usize..=3,
                ) {
                    let fields_ok = (2..=PETRI_MAX_PLACES).contains(&places)
                        && (1..=PETRI_MAX_TRANSITIONS).contains(&transitions)
                        && fork <= 1
                        && join <= 1;
                    let has_task = fork + join < transitions;
                    let counts_ok = expected_counts_ok(places, transitions, fork, join);
                    let expected_ok = fields_ok && has_task && counts_ok;
                    let res = CompiledBudget::try_new(places, transitions, fork, join);
                    prop_assert_eq!(res.is_ok(), expected_ok);
                    if fields_ok && !has_task {
                        prop_assert_eq!(res, Err(CompiledBudgetError::MissingTask));
                    } else if fields_ok && !counts_ok {
                        prop_assert_eq!(res, Err(CompiledBudgetError::InconsistentCounts));
                    }
                }

                #[test]
                fn enforces_missing_task_boundary_around_fork_plus_join(
                    places in 2usize..=PETRI_MAX_PLACES,
                    fork in 0usize..=1,
                    join in 0usize..=1,
                    delta in 0usize..=6,
                ) {
                    let transitions = (fork + join + delta).max(1);
                    let res = CompiledBudget::try_new(places, transitions, fork, join);
                    let counts_ok = expected_counts_ok(places, transitions, fork, join);
                    if transitions <= fork + join {
                        prop_assert_eq!(res, Err(CompiledBudgetError::MissingTask));
                    } else if !counts_ok {
                        prop_assert_eq!(res, Err(CompiledBudgetError::InconsistentCounts));
                    } else {
                        prop_assert!(res.is_ok());
                        if let Ok(budget) = res {
                            prop_assert_eq!(*budget.places(), places);
                            prop_assert_eq!(*budget.transitions(), transitions);
                            prop_assert_eq!(*budget.fork_transitions(), fork);
                            prop_assert_eq!(*budget.join_transitions(), join);
                            prop_assert_eq!(budget.has_fork(), fork == 1);
                            prop_assert_eq!(budget.has_join(), join == 1);
                        }
                    }
                }
            }
        }
    }

    proptest! {
        #[test]
        fn budget_never_exceeds_petri_limits(
            tasks in prop_oneof![0usize..=64, (PETRI_MAX_TRANSITIONS - 16)..=PETRI_MAX_TRANSITIONS],
            edges in prop_oneof![0usize..=64, (PETRI_MAX_PLACES - 16)..=(PETRI_MAX_PLACES + 16)],
            roots in 0usize..=70,
            leaves in 0usize..=70,
            max_in in 0usize..=70,
            max_out in 0usize..=70,
        ) {
            if let Ok(topo) = PlanTopology::try_new(tasks, edges, roots, leaves, max_in, max_out) {
                if tasks == 0 {
                    prop_assert_eq!(edges, 0);
                    prop_assert_eq!(roots, 0);
                    prop_assert_eq!(leaves, 0);
                } else if edges == 0 {
                    prop_assert_eq!(roots, tasks);
                    prop_assert_eq!(leaves, tasks);
                } else {
                    prop_assert!(roots >= 1 && roots < tasks);
                    prop_assert!(leaves >= 1 && leaves < tasks);
                    prop_assert!(edges <= tasks * (tasks - 1) / 2);
                }
                if let Some(budget) = compiled_net_budget(topo) {
                    prop_assert!(*budget.places() >= 2);
                    prop_assert!(*budget.places() <= PETRI_MAX_PLACES);
                    prop_assert!(*budget.transitions() >= 1);
                    prop_assert!(*budget.transitions() <= PETRI_MAX_TRANSITIONS);
                    prop_assert!(max_in <= PETRI_MAX_INPUT_PORTS);
                    prop_assert!(max_out <= PETRI_MAX_OUTPUT_PLACES);
                }
            }
        }

        #[test]
        fn capability_mapping_is_strictly_increasing(
            i in 0usize..(PETRI_MAX_TRANSITIONS - 1),
            delta in 1usize..=PETRI_MAX_TRANSITIONS,
        ) {
            let j = i + delta;
            if j < PETRI_MAX_TRANSITIONS {
                let ci = task_capability_raw(i);
                let cj = task_capability_raw(j);
                prop_assert!(ci.is_some() && cj.is_some());
                prop_assert!(ci < cj);
            } else {
                prop_assert_eq!(task_capability_raw(j), None);
            }
        }
    }

    mod classify_dependency_ports {
        use super::*;

        fn reachability_matrix(n: usize, edges: &[(usize, usize)]) -> Vec<Vec<bool>> {
            let mut reach = vec![vec![false; n]; n];
            for &(u, v) in edges {
                reach[u][v] = true;
            }
            for mid in 0..n {
                for u in 0..mid {
                    if reach[u][mid] {
                        for v in (mid + 1)..n {
                            if reach[mid][v] {
                                reach[u][v] = true;
                            }
                        }
                    }
                }
            }
            reach
        }

        proptest! {
            #[test]
            fn preserves_reachability_and_retains_dependency_port_for_every_non_root(
                n in 1usize..=12,
                edge_mask in prop::collection::vec(any::<bool>(), 0..=66),
            ) {
                let mut edges = Vec::new();
                let mut bit = 0usize;
                for u in 0..n {
                    for v in (u + 1)..n {
                        if bit < edge_mask.len() && edge_mask[bit] {
                            edges.push((u, v));
                        }
                        bit += 1;
                    }
                }
                let classified = classify_dependency_ports(n, &edges);
                prop_assert!(classified.is_some());
                if let Some(ports) = classified {
                    prop_assert_eq!(ports.len(), edges.len());
                    let full_reach = reachability_matrix(n, &edges);
                    let reduced_edges: Vec<(usize, usize)> = edges
                        .iter()
                        .copied()
                        .zip(ports.iter().copied())
                        .filter(|&(_, kind)| kind == PortKind::Dependency)
                        .map(|(edge, _)| edge)
                        .collect();
                    let reduced_reach = reachability_matrix(n, &reduced_edges);
                    prop_assert_eq!(reduced_reach, full_reach);

                    for v in 0..n {
                        let has_incoming = edges.iter().any(|&(_, dst)| dst == v);
                        let has_dep = reduced_edges.iter().any(|&(_, dst)| dst == v);
                        prop_assert_eq!(has_dep, has_incoming);
                    }
                }
            }

            #[test]
            fn rejects_out_of_bounds_node_count_and_non_topological_edges(
                extra in 1usize..=64,
                n in 1usize..=16,
                u in 0usize..20,
                v in 0usize..20,
            ) {
                prop_assert_eq!(
                    classify_dependency_ports(PETRI_MAX_TRANSITIONS + extra, &[]),
                    None
                );
                let valid = u < v && v < n;
                prop_assert_eq!(classify_dependency_ports(n, &[(u, v)]).is_some(), valid);
            }
        }
    }
}
