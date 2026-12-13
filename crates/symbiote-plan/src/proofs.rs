//! Verus-verified structural capacity, capability-disjointness, and topological-order proofs.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int};

use symbiote_petri::{MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS};

use crate::domain::{CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_TASK_CAPABILITY_ID};

const _: () = assert!(PETRI_MAX_PLACES == MAX_PLACES);
const _: () = assert!(PETRI_MAX_TRANSITIONS == MAX_TRANSITIONS);
const _: () = assert!(PETRI_MAX_INPUT_PORTS == MAX_INPUT_PORTS);
const _: () = assert!(PETRI_MAX_OUTPUT_PLACES == MAX_OUTPUT_PLACES);
const _: () = assert!(PLAN_FIRST_TASK_CAP == FIRST_TASK_CAPABILITY_ID);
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
    /// Exact `Place` count in `2..=256`.
    #[verin(2..=256)]
    places: usize,
    /// Exact `Transition` count in `1..=256`.
    #[verin(1..=256)]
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
    pub const PETRI_MAX_PLACES: usize = 256;

    /// Local mirror of `symbiote_petri::MAX_TRANSITIONS` verified at compile time.
    pub const PETRI_MAX_TRANSITIONS: usize = 256;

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
                    && (edges as int) <= (tasks as int) * ((tasks - 1) as int) / 2
                        - if (roots as int) + (leaves as int) <= (tasks as int) {
                            (roots as int) * ((roots - 1) as int) / 2
                                + (leaves as int) * ((leaves - 1) as int) / 2
                        } else {
                            0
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
                    }
                }
                let excluded = if r + l <= t {
                    r * (r - 1) / 2 + l * (l - 1) / 2
                } else {
                    0
                };
                (edges as u128) <= t * (t - 1) / 2 - excluded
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
        /// transition structural lower bounds:
        ///
        /// - Single-root single-leaf plans (`fork == 0 && join == 0`) require
        ///   `places >= transitions + 1`.
        /// - Plans with a synthetic `PlanFork` or `PlanJoin` (`fork == 1 || join == 1`)
        ///   require at least four transitions (`>= 2` tasks with fork+join or `>= 3`
        ///   tasks with one synthetic transition) and `places >= transitions + 2`.
        pub open spec fn spec_consistent_counts(
            places: usize,
            transitions: usize,
            fork: usize,
            join: usize,
        ) -> bool {
            if fork == 0 && join == 0 {
                places >= transitions + 1
            } else {
                transitions >= 4 && places >= transitions + 2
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
            if *fork == 0 && *join == 0 {
                *places > *transitions
            } else {
                *transitions >= 4 && *places >= 2 && *places - 2 >= *transitions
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
            || tasks > PETRI_MAX_TRANSITIONS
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

        CompiledBudget::try_new(places, transitions, fork_transitions, join_transitions).ok()
    }

    /// Map a canonical topological task index (`0..PETRI_MAX_TRANSITIONS`) to its
    /// raw `CapabilityId` value (`1001..=1256`), guaranteed disjoint from
    /// `CAP_PLAN_FORK` (`1`) and `CAP_PLAN_JOIN` (`2`).
    #[inline]
    #[must_use]
    pub const fn task_capability_raw(task_index: usize) -> (out: Option<u16>)
        ensures
            out matches Some(cap) ==> (
                task_index < PETRI_MAX_TRANSITIONS
                && cap as usize == PLAN_FIRST_TASK_CAP as usize + task_index
                && cap >= PLAN_FIRST_TASK_CAP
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
}

#[cfg(test)]
mod tests {
    use super::{
        CompiledBudget, CompiledBudgetError, PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES,
        PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS, PLAN_FIRST_TASK_CAP, PlanTopology,
        compiled_net_budget, is_topologically_ordered, task_capability_raw,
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
                // Exceeding root/leaf-refined simple-DAG bounds.
                (4, 3, 1, 3, 3, 3),
                (4, 3, 3, 1, 3, 3),
                (4, 2, 3, 3, 2, 2),
                (4, 2, 3, 3, 1, 1),
                (5, 9, 2, 2, 3, 3),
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
        }
    }

    mod compiled_budget {
        use super::*;

        mod try_new {
            use super::*;

            #[test]
            fn accepts_budgets_with_at_least_one_task_and_rejects_missing_task() {
                for (places, transitions, fork, join) in
                    [(2, 1, 0, 0), (6, 4, 1, 0), (6, 4, 0, 1), (6, 4, 1, 1), (256, 254, 1, 1)]
                {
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
                    (3, 3, 0, 0),
                    (2, 2, 1, 0),
                    (2, 2, 0, 1),
                    (2, 3, 1, 1),
                    (5, 4, 1, 0),
                    (5, 4, 0, 1),
                    (5, 4, 1, 1),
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
                assert!(CompiledBudget::try_new(257, 1, 0, 0).is_err());
                assert!(CompiledBudget::try_new(2, 0, 0, 0).is_err());
                assert!(CompiledBudget::try_new(2, 257, 0, 0).is_err());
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
                    (3, 3, 0, 0),
                    (5, 4, 1, 1),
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
                // Tasks exceed PETRI_MAX_TRANSITIONS.
                (
                    PETRI_MAX_TRANSITIONS + 1,
                    0,
                    PETRI_MAX_TRANSITIONS + 1,
                    PETRI_MAX_TRANSITIONS + 1,
                    0,
                    0,
                ),
                // Edges exceed PETRI_MAX_PLACES.
                (25, PETRI_MAX_PLACES + 1, 1, 1, 24, 24),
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
                // 2 + edges exceeds PETRI_MAX_PLACES (24 * 23 / 2 = 276 >= 255).
                (24, PETRI_MAX_PLACES - 1, 1, 1, 23, 23),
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
                Some(PLAN_FIRST_TASK_CAP + 255)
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
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{
        CompiledBudget, CompiledBudgetError, PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES,
        PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS, PlanTopology, compiled_net_budget,
        task_capability_raw,
    };

    mod compiled_budget {
        use super::*;

        mod try_new {
            use super::*;

            proptest! {
                #[test]
                fn matches_bounds_and_requires_task_transition(
                    places in 0usize..=260,
                    transitions in prop_oneof![0usize..=6, 7usize..=260],
                    fork in 0usize..=3,
                    join in 0usize..=3,
                ) {
                    let fields_ok = (2..=256).contains(&places)
                        && (1..=256).contains(&transitions)
                        && fork <= 1
                        && join <= 1;
                    let has_task = fork + join < transitions;
                    let counts_ok = if fork == 0 && join == 0 {
                        places > transitions
                    } else {
                        transitions >= 4 && places >= transitions + 2
                    };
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
                    places in 2usize..=256,
                    fork in 0usize..=1,
                    join in 0usize..=1,
                    delta in 0usize..=4,
                ) {
                    let transitions = (fork + join + delta).max(1);
                    let res = CompiledBudget::try_new(places, transitions, fork, join);
                    let counts_ok = if fork == 0 && join == 0 {
                        places > transitions
                    } else {
                        transitions >= 4 && places >= transitions + 2
                    };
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
            tasks in 0usize..=270,
            edges in 0usize..=270,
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
        fn capability_mapping_is_strictly_increasing(i in 0usize..255, delta in 1usize..=255) {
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
}
