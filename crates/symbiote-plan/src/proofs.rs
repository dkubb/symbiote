//! Verus-verified structural capacity, capability-disjointness, and topological-order proofs.

use alloc::vec::Vec;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecBitAnd, SpecBitOr, SpecShl, int};

use symbiote_kernel::CapabilityId;
use symbiote_petri::{
    GuardTag, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PortKind,
    TransitionId,
};

use crate::domain::{
    CAP_PLAN_FORK, CAP_PLAN_JOIN, FIRST_GATE_CAPABILITY_ID, FIRST_GATE_PASS_CAPABILITY_ID,
    FIRST_TASK_CAPABILITY_ID, GATE_FAIL_GUARD, GATE_PASS_GUARD, LAST_GATE_CAPABILITY_ID,
    LAST_GATE_PASS_CAPABILITY_ID, LAST_TASK_CAPABILITY_ID, MAX_TASK_TRIES, TaskAttempt,
    TaskTryNumber, WORK_DONE_GUARD,
};
use crate::net_size::NetSize;

const _: () = assert!(PETRI_MAX_PLACES == MAX_PLACES);
const _: () = assert!(PETRI_MAX_TRANSITIONS == MAX_TRANSITIONS);
const _: () = assert!(PETRI_MAX_TRANSITIONS == crate::domain::MAX_PLAN_TASKS);
const _: () = assert!(PETRI_MAX_INPUT_PORTS == MAX_INPUT_PORTS);
const _: () = assert!(crate::domain::MAX_DEPENDS_PER_TASK <= PETRI_MAX_INPUT_PORTS);
const _: () =
    assert!(crate::domain::MAX_PLAN_TASKS * crate::domain::MAX_DEPENDS_PER_TASK == 65_536);
const _: () = assert!(PETRI_MAX_OUTPUT_PLACES == MAX_OUTPUT_PLACES);
const _: () = assert!(PLAN_FIRST_TASK_CAP == FIRST_TASK_CAPABILITY_ID);
const _: () = assert!(PLAN_LAST_TASK_CAP == LAST_TASK_CAPABILITY_ID);
const _: () = assert!(PLAN_FIRST_GATE_CAP == FIRST_GATE_CAPABILITY_ID);
const _: () = assert!(PLAN_LAST_GATE_CAP == LAST_GATE_CAPABILITY_ID);
const _: () = assert!(PLAN_FIRST_GATE_PASS_CAP == FIRST_GATE_PASS_CAPABILITY_ID);
const _: () = assert!(PLAN_LAST_GATE_PASS_CAP == LAST_GATE_PASS_CAPABILITY_ID);
const _: () = assert!(
    PLAN_LAST_TASK_CAP as usize == PLAN_FIRST_TASK_CAP as usize + PETRI_MAX_TRANSITIONS - 1
);
const _: () = assert!(
    PLAN_LAST_GATE_CAP as usize == PLAN_FIRST_GATE_CAP as usize + PETRI_MAX_TRANSITIONS - 1
);
const _: () = assert!(
    PLAN_LAST_GATE_PASS_CAP as usize
        == PLAN_FIRST_GATE_PASS_CAP as usize + PETRI_MAX_TRANSITIONS - 1
);
const _: () = assert!(PLAN_FORK_CAP_RAW == CAP_PLAN_FORK.as_u16());
const _: () = assert!(PLAN_JOIN_CAP_RAW == CAP_PLAN_JOIN.as_u16());
const _: () = assert!(PLAN_MAX_TASK_TRIES == MAX_TASK_TRIES);
const _: () = assert!(PLAN_WORK_DONE_GUARD_RAW == WORK_DONE_GUARD.as_u16());
const _: () = assert!(PLAN_GATE_PASS_GUARD_RAW == GATE_PASS_GUARD.as_u16());
const _: () = assert!(PLAN_GATE_FAIL_GUARD_RAW == GATE_FAIL_GUARD.as_u16());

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
    "compiled budget place and transition counts must satisfy compiled workflow structural lower and upper bounds",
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

    /// Local mirror of `FIRST_GATE_CAPABILITY_ID` (`2025`).
    pub const PLAN_FIRST_GATE_CAP: u16 = 2025;

    /// Local mirror of `LAST_GATE_CAPABILITY_ID` (`3048`).
    pub const PLAN_LAST_GATE_CAP: u16 = 3048;

    /// Local mirror of `FIRST_GATE_PASS_CAPABILITY_ID` (`3049`).
    pub const PLAN_FIRST_GATE_PASS_CAP: u16 = 3049;

    /// Local mirror of `LAST_GATE_PASS_CAPABILITY_ID` (`4072`).
    pub const PLAN_LAST_GATE_PASS_CAP: u16 = 4072;

    /// Local mirror of `MAX_TASK_TRIES` (`8`).
    pub const PLAN_MAX_TASK_TRIES: u8 = 8;

    /// Local mirror of `WORK_DONE_GUARD` raw `u16` value (`1`).
    pub const PLAN_WORK_DONE_GUARD_RAW: u16 = 1;

    /// Local mirror of `GATE_PASS_GUARD` raw `u16` value (`1`).
    pub const PLAN_GATE_PASS_GUARD_RAW: u16 = 1;

    /// Local mirror of `GATE_FAIL_GUARD` raw `u16` value (`2`).
    pub const PLAN_GATE_FAIL_GUARD_RAW: u16 = 2;

    /// Kernel-transition ticks consumed per compiled `Transition` in a clean
    /// single-attempt execution (`CreateJob`, `SubmitJob`, `MarkRunning`,
    /// `ReportSuccess`).
    pub const PLAN_TRANSITION_LIFECYCLE_TICKS: u16 = 4;

    /// Terminal completion observation tick after the final compiled `Job` succeeds.
    pub const PLAN_COMPLETION_TICKS: u16 = 1;

    /// Worst-case clean kernel-transition tick bound for any compiled plan
    /// represented by [`CompiledBudget`] (`4 * PETRI_MAX_TRANSITIONS + 1 = 4_097`).
    #[expect(
        clippy::cast_possible_truncation,
        reason = "PETRI_MAX_TRANSITIONS is 1024 <= u16::MAX"
    )]
    pub const MAX_COMPILED_PLAN_TICKS: u16 =
        (PETRI_MAX_TRANSITIONS as u16) * PLAN_TRANSITION_LIFECYCLE_TICKS + PLAN_COMPLETION_TICKS;

    /// Crate-internal topological counts summarizing a validated `TaskGraph` prior to
    /// `WorkflowNet` compilation.
    ///
    /// Kept crate-internal because arbitrary 6-tuples `(tasks, edges, roots, leaves,
    /// max_in_degree, max_out_degree)` admit mathematically impossible simple-DAG
    /// degree sequences; only [`crate::TaskGraph::compiled_budget`] derives instances
    /// from an actual acyclic `TaskGraph`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct PlanTopology {
        tasks: usize,
        edges: usize,
        roots: usize,
        leaves: usize,
        max_in_degree: usize,
        max_out_degree: usize,
    }

    impl PlanTopology {
        #[verifier::type_invariant]
        closed spec fn inv(&self) -> bool {
            self.tasks <= PETRI_MAX_TRANSITIONS
                && self.edges <= 65_536
                && self.roots <= PETRI_MAX_TRANSITIONS
                && self.leaves <= PETRI_MAX_TRANSITIONS
                && self.max_in_degree <= PETRI_MAX_INPUT_PORTS
                && self.max_out_degree <= PETRI_MAX_TRANSITIONS
                && Self::spec_consistent(
                    self.tasks,
                    self.edges,
                    self.roots,
                    self.leaves,
                    self.max_in_degree,
                    self.max_out_degree,
                )
        }

        /// Spec projection of task count.
        pub(crate) closed spec fn spec_tasks(self) -> usize {
            self.tasks
        }

        /// Spec projection of internal edge count.
        pub(crate) closed spec fn spec_edges(self) -> usize {
            self.edges
        }

        /// Spec projection of root count.
        pub(crate) closed spec fn spec_roots(self) -> usize {
            self.roots
        }

        /// Spec projection of leaf count.
        pub(crate) closed spec fn spec_leaves(self) -> usize {
            self.leaves
        }

        /// Spec projection of maximum in-degree.
        pub(crate) closed spec fn spec_max_in_degree(self) -> usize {
            self.max_in_degree
        }

        /// Spec projection of maximum out-degree.
        pub(crate) closed spec fn spec_max_out_degree(self) -> usize {
            self.max_out_degree
        }

        /// Construct a crate-internal [`PlanTopology`] from degree counts already derived
        /// from a validated acyclic [`crate::TaskGraph`].
        #[inline]
        #[must_use]
        pub(crate) const fn from_validated_dag(
            tasks: usize,
            edges: usize,
            roots: usize,
            leaves: usize,
            max_in_degree: usize,
            max_out_degree: usize,
        ) -> (out: Self)
            requires
                tasks <= PETRI_MAX_TRANSITIONS,
                edges <= 65_536,
                roots <= PETRI_MAX_TRANSITIONS,
                leaves <= PETRI_MAX_TRANSITIONS,
                max_in_degree <= PETRI_MAX_INPUT_PORTS,
                max_out_degree <= PETRI_MAX_TRANSITIONS,
                Self::spec_consistent(
                    tasks,
                    edges,
                    roots,
                    leaves,
                    max_in_degree,
                    max_out_degree,
                ),
            ensures
                out.spec_tasks() == tasks,
                out.spec_edges() == edges,
                out.spec_roots() == roots,
                out.spec_leaves() == leaves,
                out.spec_max_in_degree() == max_in_degree,
                out.spec_max_out_degree() == max_out_degree,
        {
            Self { tasks, edges, roots, leaves, max_in_degree, max_out_degree }
        }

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
        pub(crate) open spec fn spec_consistent(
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
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::check passes model fields by shared reference"
        )]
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
                places > transitions
                    && (places as int)
                        <= 2
                            + (transitions as int)
                                * (if transitions > 0 { (transitions - 1) as int } else { 0int })
                                / 2
            } else {
                transitions >= 4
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
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::check passes model fields by shared reference"
        )]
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
                if places <= transitions {
                    return false;
                }
                let t = transitions as u128;
                let t_prev = t.saturating_sub(1);
                proof {
                    assert((t as int) * (t_prev as int) <= u128::MAX as int)
                        by (nonlinear_arith)
                        requires
                            0 <= t as int,
                            t as int <= u64::MAX as int,
                            t_prev as int
                                == (if transitions > 0 { (transitions - 1) as int } else { 0int });
                    assert(2 + (t as int) * (t_prev as int) / 2 <= u128::MAX as int)
                        by (nonlinear_arith)
                        requires
                            0 <= t as int,
                            t as int <= u64::MAX as int,
                            t_prev as int
                                == (if transitions > 0 { (transitions - 1) as int } else { 0int });
                }
                (places as u128) <= 2u128 + t * t_prev / 2
            } else if transitions >= 4 && (places as u128) >= (transitions as u128) + 2u128 {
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

        /// Compute the worst-case clean execution tick bound (`4 * transitions + 1`)
        /// for this [`CompiledBudget`] (`5..=MAX_COMPILED_PLAN_TICKS`).
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves transitions <= PETRI_MAX_TRANSITIONS (1024 <= u16::MAX)"
        )]
        pub const fn worst_case_clean_ticks(self) -> (out: u16)
            ensures
                out as int == (self.spec_transitions() as int)
                    * (PLAN_TRANSITION_LIFECYCLE_TICKS as int)
                    + (PLAN_COMPLETION_TICKS as int),
                5 <= out && out <= MAX_COMPILED_PLAN_TICKS,
        {
            (*self.transitions() as u16) * PLAN_TRANSITION_LIFECYCLE_TICKS + PLAN_COMPLETION_TICKS
        }
    }

    /// Compute the exact `Place` and `Transition` budget for compiling `topology`,
    /// or `None` when `topology` is empty or exceeds `symbiote_petri` place,
    /// transition, or port bounds.
    #[inline]
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "Verus proof blocks and specification clauses expand the source line span"
    )]
    pub(crate) fn compiled_net_budget(topology: PlanTopology) -> (out: Option<CompiledBudget>)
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
        proof {
            vstd::prelude::use_type_invariant(&topology);
        }
        let tasks = topology.tasks;
        let edges = topology.edges;
        let roots = topology.roots;
        let leaves = topology.leaves;
        let max_out_degree = topology.max_out_degree;

        if tasks == 0 || max_out_degree > PETRI_MAX_OUTPUT_PLACES {
            return None;
        }

        let Ok(size) = NetSize::try_new(tasks, edges, roots, leaves) else {
            return None;
        };
        let places = size.places();
        let transitions = size.transitions();
        #[expect(
            clippy::bool_to_int_with_if,
            reason = "Verus exec proof keeps explicit branch instead of usize::from(bool)"
        )]
        let fork_transitions: usize = if size.has_fork() { 1 } else { 0 };
        #[expect(
            clippy::bool_to_int_with_if,
            reason = "Verus exec proof keeps explicit branch instead of usize::from(bool)"
        )]
        let join_transitions: usize = if size.has_join() { 1 } else { 0 };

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

    /// Empty DAG topologies satisfy `PlanTopology::spec_consistent` iff all counts are zero.
    proof fn lemma_empty_topology_consistent(
        edges: usize,
        roots: usize,
        leaves: usize,
        max_in: usize,
        max_out: usize,
    )
        ensures
            PlanTopology::spec_consistent(0, edges, roots, leaves, max_in, max_out)
                <==> (edges == 0 && roots == 0 && leaves == 0 && max_in == 0 && max_out == 0),
    {
    }

    /// Every non-empty edgeless DAG has every task as both a root and a leaf.
    proof fn lemma_edgeless_topology_consistent(tasks: usize)
        requires
            1 <= tasks <= PETRI_MAX_TRANSITIONS,
        ensures
            PlanTopology::spec_consistent(tasks, 0, tasks, tasks, 0, 0),
    {
    }

    /// Every single-task consistent topology is edgeless with one root and one leaf.
    proof fn lemma_single_task_topology_forced(tracked topology: PlanTopology)
        requires
            topology.spec_tasks() == 1,
        ensures
            topology.spec_edges() == 0,
            topology.spec_roots() == 1,
            topology.spec_leaves() == 1,
            topology.spec_max_in_degree() == 0,
            topology.spec_max_out_degree() == 0,
    {
        vstd::prelude::use_type_invariant(&topology);
    }

    /// Every linear chain of `n >= 2` tasks satisfies `PlanTopology::spec_consistent`.
    proof fn lemma_chain_topology_consistent(n: usize)
        requires
            2 <= n <= PETRI_MAX_TRANSITIONS,
        ensures
            PlanTopology::spec_consistent(n, (n - 1) as usize, 1, 1, 1, 1),
    {
        assert(((n - 1) as int) <= (n as int) * ((n - 1) as int) / 2) by (nonlinear_arith)
            requires
                2 <= n as int;
    }

    /// Every 1-to-`k` star fan-out DAG satisfies `PlanTopology::spec_consistent`.
    proof fn lemma_star_fanout_topology_consistent(k: usize)
        requires
            1 <= k < PETRI_MAX_TRANSITIONS,
        ensures
            PlanTopology::spec_consistent((k + 1) as usize, k, 1, k, 1, k),
    {
        let t = (k + 1) as int;
        assert(
            t * (t - 1) / 2 - (k as int) * ((k - 1) as int) / 2 == k as int
                && ((k as int) - 1) / (k as int) == 0
                && ((k as int) - 1) / 1 < k as int
        ) by (nonlinear_arith)
            requires
                1 <= k as int,
                t == k as int + 1;
    }

    /// Every `k`-to-1 star fan-in DAG satisfies `PlanTopology::spec_consistent`.
    proof fn lemma_star_fanin_topology_consistent(k: usize)
        requires
            1 <= k <= PETRI_MAX_INPUT_PORTS,
        ensures
            PlanTopology::spec_consistent((k + 1) as usize, k, k, 1, k, 1),
    {
        let t = (k + 1) as int;
        assert(
            t * (t - 1) / 2 - (k as int) * ((k - 1) as int) / 2 == k as int
                && ((k as int) - 1) / (k as int) == 0
                && ((k as int) - 1) / 1 < k as int
        ) by (nonlinear_arith)
            requires
                1 <= k as int,
                t == k as int + 1;
    }

    /// A complete acyclic tournament on `n` tasks reaches the exact simple-DAG edge ceiling.
    proof fn lemma_complete_dag_reaches_exact_edge_ceiling(n: usize)
        requires
            2 <= n <= PETRI_MAX_INPUT_PORTS,
        ensures
            PlanTopology::spec_consistent(
                n,
                ((n as int) * ((n - 1) as int) / 2) as usize,
                1,
                1,
                (n - 1) as usize,
                (n - 1) as usize,
            ),
            !PlanTopology::spec_consistent(
                n,
                ((n as int) * ((n - 1) as int) / 2 + 1) as usize,
                1,
                1,
                (n - 1) as usize,
                (n - 1) as usize,
            ),
    {
        let m = (n as int) * ((n - 1) as int) / 2;
        assert(
            1 <= m
                && m + 1 <= 2048
                && m >= (n - 1) as int
                && (n - 1) as int - 1 <= m - ((n - 1) as int)
                && (m - 1) / ((n - 1) as int) < (n - 1) as int
        ) by (nonlinear_arith)
            requires
                2 <= n as int,
                n as int <= 64,
                m == (n as int) * ((n - 1) as int) / 2;
    }

    /// When `roots + leaves <= tasks`, simple-DAG consistency forbids edges among roots or leaves.
    proof fn lemma_disjoint_root_leaf_edge_bound(tracked topology: PlanTopology)
        requires
            topology.spec_edges() > 0,
            (topology.spec_roots() as int) + (topology.spec_leaves() as int)
                <= topology.spec_tasks() as int,
        ensures
            (topology.spec_edges() as int)
                <= (topology.spec_tasks() as int) * ((topology.spec_tasks() - 1) as int) / 2
                    - (topology.spec_roots() as int) * ((topology.spec_roots() - 1) as int) / 2
                    - (topology.spec_leaves() as int) * ((topology.spec_leaves() - 1) as int) / 2,
    {
        vstd::prelude::use_type_invariant(&topology);
    }

    /// When `roots + leaves > tasks`, simple-DAG consistency bounds edges by `(tasks - leaves) * (tasks - roots)`.
    proof fn lemma_overlapping_root_leaf_edge_bound(tracked topology: PlanTopology)
        requires
            topology.spec_edges() > 0,
            (topology.spec_roots() as int) + (topology.spec_leaves() as int)
                > topology.spec_tasks() as int,
        ensures
            (topology.spec_edges() as int)
                <= ((topology.spec_tasks() - topology.spec_leaves()) as int)
                    * ((topology.spec_tasks() - topology.spec_roots()) as int),
    {
        vstd::prelude::use_type_invariant(&topology);
    }

    /// Any topology admitted into a `CompiledBudget` has at most `PETRI_MAX_PLACES - 2` edges.
    proof fn lemma_admitted_topology_edges_bounded(topology: PlanTopology)
        requires
            topology.spec_tasks() > 0,
            2 + topology.spec_edges()
                + (if topology.spec_roots() > 1 { topology.spec_roots() } else { 0usize })
                + (if topology.spec_leaves() > 1 { topology.spec_leaves() } else { 0usize })
                <= PETRI_MAX_PLACES,
        ensures
            topology.spec_edges() <= PETRI_MAX_PLACES - 2,
    {
    }

    /// Every `CompiledBudget` always allocates strictly more places than transitions.
    proof fn lemma_compiled_budget_places_exceed_transitions(tracked budget: CompiledBudget)
        ensures
            budget.spec_places() > budget.spec_transitions(),
    {
        vstd::prelude::use_type_invariant(&budget);
    }

    /// Every `CompiledBudget` leaves at least one non-synthetic task transition.
    proof fn lemma_compiled_budget_retains_task_transition(tracked budget: CompiledBudget)
        ensures
            budget.spec_fork_transitions() + budget.spec_join_transitions()
                < budget.spec_transitions(),
    {
        vstd::prelude::use_type_invariant(&budget);
    }

    /// Worst-case clean ticks increase strictly with compiled transition count.
    proof fn lemma_compiled_budget_ticks_strictly_monotonic(
        smaller: CompiledBudget,
        larger: CompiledBudget,
    )
        requires
            smaller.spec_transitions() < larger.spec_transitions(),
        ensures
            (smaller.spec_transitions() as int) * (PLAN_TRANSITION_LIFECYCLE_TICKS as int)
                + (PLAN_COMPLETION_TICKS as int)
                < (larger.spec_transitions() as int) * (PLAN_TRANSITION_LIFECYCLE_TICKS as int)
                    + (PLAN_COMPLETION_TICKS as int),
    {
    }

    /// Synthetic fork/join presence forces at least 4 transitions and `transitions + 2` places.
    proof fn lemma_synthetic_steps_enforce_lower_bounds(tracked budget: CompiledBudget)
        requires
            budget.spec_fork_transitions() == 1 || budget.spec_join_transitions() == 1,
        ensures
            budget.spec_transitions() >= 4,
            budget.spec_places() >= budget.spec_transitions() + 2,
    {
        vstd::prelude::use_type_invariant(&budget);
    }

    /// Every `PlanTopology` invariant bounds `max_in_degree` within `PETRI_MAX_INPUT_PORTS`.
    proof fn lemma_topology_in_degree_within_petri_limit(tracked topology: PlanTopology)
        ensures
            topology.spec_max_in_degree() <= PETRI_MAX_INPUT_PORTS,
    {
        vstd::prelude::use_type_invariant(&topology);
    }

    /// The three gate-loop capability bands partition `1001..=4072` in strictly ascending order.
    proof fn lemma_capability_bands_strictly_ordered(i: usize, j: usize, k: usize)
        requires
            i < PETRI_MAX_TRANSITIONS,
            j < PETRI_MAX_TRANSITIONS,
            k < PETRI_MAX_TRANSITIONS,
        ensures
            (PLAN_FIRST_TASK_CAP as int) + (i as int) < (PLAN_FIRST_GATE_CAP as int) + (j as int),
            (PLAN_FIRST_GATE_CAP as int) + (j as int)
                < (PLAN_FIRST_GATE_PASS_CAP as int) + (k as int),
    {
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

    /// Split a forward path of length > 2 into its prefix `u ->+ w` and final edge `w -> v`.
    proof fn lemma_path_split_last(
        edges: Seq<(usize, usize)>,
        path: Seq<int>,
        u: int,
        v: int,
    )
        requires
            spec_is_path(edges, path, u, v),
            path.len() > 2,
        ensures
            spec_is_path(edges, path.subrange(0, path.len() - 1), u, path[path.len() - 2]),
            path[path.len() - 2] < v,
            spec_has_edge(edges, path[path.len() - 2], v),
    {
        let prefix = path.subrange(0, path.len() - 1);
        let last = path.len() - 2;
        assert(prefix.len() == path.len() - 1);
        assert(prefix[0] == path[0]);
        assert(prefix[prefix.len() - 1] == path[last]);
        assert(path[last] < path[last + 1] && spec_has_edge(edges, path[last], path[last + 1]));
        assert forall|i: int| 0 <= i && i < prefix.len() - 1 implies (
            #[trigger] prefix[i] < prefix[i + 1]
            && spec_has_edge(edges, prefix[i], prefix[i + 1])
        ) by {
            assert(prefix[i] == path[i]);
            assert(prefix[i + 1] == path[i + 1]);
        };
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
            lemma_path_split_last(edges, path, u, v);
            lemma_path_strictly_increasing(edges, prefix, u, w);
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
            lemma_path_split_last(edges, path, u, v);
            lemma_path_strictly_increasing(edges, prefix, u, w);
            assert(spec_reachable(edges, u, w));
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
    #[expect(
        clippy::too_many_lines,
        reason = "Verus loop invariants and proof blocks expand the source line span"
    )]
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

    /// Prove that every compiled plan's transition binding count fits within both
    /// `PETRI_MAX_TRANSITIONS` (`1_024`) and `MAX_PLAN_TASKS + 2` (`1_026`).
    pub proof fn lemma_compiled_bindings_bounded(tracked budget: CompiledBudget)
        ensures
            budget.spec_transitions() <= PETRI_MAX_TRANSITIONS,
            budget.spec_transitions() <= PETRI_MAX_TRANSITIONS + 2,
    {
        vstd::prelude::use_type_invariant(budget);
    }

    /// Map a canonical unrolled attempt slot (`0..PETRI_MAX_TRANSITIONS`) to its
    /// raw gate `CapabilityId` value (`2025..=3048`), guaranteed disjoint from
    /// synthetic fork/join, task, and gate-pass capabilities.
    #[inline]
    #[must_use]
    pub const fn gate_capability_raw(slot: usize) -> (out: Option<u16>)
        ensures
            out matches Some(cap) ==> (
                slot < PETRI_MAX_TRANSITIONS
                && cap as usize == PLAN_FIRST_GATE_CAP as usize + slot
                && cap >= PLAN_FIRST_GATE_CAP
                && cap <= PLAN_LAST_GATE_CAP
                && cap != PLAN_FORK_CAP_RAW
                && cap != PLAN_JOIN_CAP_RAW
                && cap > PLAN_LAST_TASK_CAP
                && cap < PLAN_FIRST_GATE_PASS_CAP
            ),
            out.is_none() ==> slot >= PETRI_MAX_TRANSITIONS,
    {
        if slot >= PETRI_MAX_TRANSITIONS {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "slot < PETRI_MAX_TRANSITIONS guarantees PLAN_FIRST_GATE_CAP + slot fits in u16"
        )]
        Some((PLAN_FIRST_GATE_CAP as usize + slot) as u16)
    }

    /// Map a canonical unrolled attempt slot (`0..PETRI_MAX_TRANSITIONS`) to its
    /// raw synthetic gate-pass `CapabilityId` value (`3049..=4072`), guaranteed
    /// disjoint from synthetic fork/join, task, and gate capabilities.
    #[inline]
    #[must_use]
    pub const fn gate_pass_capability_raw(slot: usize) -> (out: Option<u16>)
        ensures
            out matches Some(cap) ==> (
                slot < PETRI_MAX_TRANSITIONS
                && cap as usize == PLAN_FIRST_GATE_PASS_CAP as usize + slot
                && cap >= PLAN_FIRST_GATE_PASS_CAP
                && cap <= PLAN_LAST_GATE_PASS_CAP
                && cap != PLAN_FORK_CAP_RAW
                && cap != PLAN_JOIN_CAP_RAW
                && cap > PLAN_LAST_GATE_CAP
            ),
            out.is_none() ==> slot >= PETRI_MAX_TRANSITIONS,
    {
        if slot >= PETRI_MAX_TRANSITIONS {
            return None;
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "slot < PETRI_MAX_TRANSITIONS guarantees PLAN_FIRST_GATE_PASS_CAP + slot fits in u16"
        )]
        Some((PLAN_FIRST_GATE_PASS_CAP as usize + slot) as u16)
    }

    /// The transition itself identifies a trial, outside all attempt bands.
    pub(crate) fn gate_trial_capability(transition: TransitionId) -> (out: CapabilityId)
        ensures
            out@ == PLAN_LAST_GATE_PASS_CAP + transition@,
            out@ > PLAN_LAST_GATE_PASS_CAP,
            out@ > PLAN_JOIN_CAP_RAW,
            out@ > PLAN_FORK_CAP_RAW,
    {
        CapabilityId::saturating_from_u16(PLAN_LAST_GATE_PASS_CAP + transition.as_u16())
    }

    /// Proof that task, gate, gate-pass, fork, and join capabilities are pairwise disjoint
    /// across all valid attempt slots.
    pub proof fn lemma_gate_loop_capability_disjoint(i: usize, j: usize)
        requires
            i < PETRI_MAX_TRANSITIONS,
            j < PETRI_MAX_TRANSITIONS,
        ensures
            PLAN_FIRST_TASK_CAP as usize + i != PLAN_FIRST_GATE_CAP as usize + j,
            PLAN_FIRST_TASK_CAP as usize + i != PLAN_FIRST_GATE_PASS_CAP as usize + j,
            PLAN_FIRST_GATE_CAP as usize + i != PLAN_FIRST_GATE_PASS_CAP as usize + j,
            PLAN_FIRST_GATE_CAP as usize + i != PLAN_FORK_CAP_RAW as usize,
            PLAN_FIRST_GATE_CAP as usize + i != PLAN_JOIN_CAP_RAW as usize,
            PLAN_FIRST_GATE_PASS_CAP as usize + i != PLAN_FORK_CAP_RAW as usize,
            PLAN_FIRST_GATE_PASS_CAP as usize + i != PLAN_JOIN_CAP_RAW as usize,
    {
    }

    /// Proof that gate pass and gate fail decision guards are distinct, satisfying
    /// `ConflictsResolved` at every unrolled gate-decision `Place`.
    pub proof fn lemma_gate_loop_guards_disjoint()
        ensures
            PLAN_GATE_PASS_GUARD_RAW != PLAN_GATE_FAIL_GUARD_RAW,
    {
    }

    /// Proof that every directed edge in the unrolled gate-loop net strictly increases
    /// transition index (`work(t, k) < gate(t, k) < pass(t, k)`,
    /// `gate(t, k) < work(t, k + 1)`, and `pass(u, k) < work(v, 0)` for `u < v`),
    /// proving acyclicity by construction. The cumulative trial counts shift
    /// the work steps, with the new trials directly before each task.
    pub proof fn lemma_gate_loop_strictly_acyclic(
        first_task: int,
        u: int,
        v: int,
        k: int,
        max_tries: int,
        through_u: int,
        before_v: int,
        through_v: int,
        i: int,
    )
        requires
            0 <= through_u <= before_v <= through_v,
            0 <= first_task <= 1,
            1 <= max_tries <= PLAN_MAX_TASK_TRIES,
            0 <= u < v,
            0 <= k < max_tries,
        ensures
            // Intra-attempt ordering: work -> gate -> pass
            first_task + through_u + 3 * (u * max_tries + k) < first_task + through_u + 3 * (u * max_tries + k) + 1,
            first_task + through_u + 3 * (u * max_tries + k) + 1 < first_task + through_u + 3 * (u * max_tries + k) + 2,
            // Retry feedback ordering: gate(u, k) -> work(u, k + 1) when k + 1 < max_tries
            k + 1 < max_tries ==> (
                first_task + through_u + 3 * (u * max_tries + k) + 1
                    < first_task + through_u + 3 * (u * max_tries + (k + 1))
            ),
            // Dependencies target the first trial, or work when there are none.
            first_task + through_u + 3 * (u * max_tries + k) + 2 < first_task + before_v + 3 * (v * max_tries),
            // Every trial advances by one up to and including the first work step.
            before_v <= i < through_v ==> (
                first_task + i + 3 * (v * max_tries)
                    < first_task + i + 1 + 3 * (v * max_tries)
                    <= first_task + through_v + 3 * (v * max_tries)
            ),
    {
        assert(u * max_tries + k + 1 <= (u + 1) * max_tries) by (nonlinear_arith)
            requires
                0 <= u,
                0 <= k < max_tries;
        assert((u + 1) * max_tries <= v * max_tries) by (nonlinear_arith)
            requires
                u + 1 <= v,
                1 <= max_tries;
    }

    /// Closed routing decision for a provider work `Transition` outcome in a gate loop.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum WorkOutcomeDecision {
        /// Provider claimed `done` (`WORK_DONE_GUARD`), routing the `Token` to the external gate.
        RouteToGate,
        /// Provider did not claim `done`; halt without running external gates or unblocking dependents.
        HaltWithoutGate,
    }

    /// Classify a work `Transition` `GuardTag` outcome inside a gate-loop `WorkflowNet`.
    #[inline]
    #[must_use]
    pub const fn classify_work_transition_outcome(outcome: GuardTag) -> (out: WorkOutcomeDecision)
        ensures
            (outcome@ == PLAN_WORK_DONE_GUARD_RAW) <==> (out == WorkOutcomeDecision::RouteToGate),
            (outcome@ != PLAN_WORK_DONE_GUARD_RAW) <==> (out == WorkOutcomeDecision::HaltWithoutGate),
    {
        if outcome.as_u16() == PLAN_WORK_DONE_GUARD_RAW {
            WorkOutcomeDecision::RouteToGate
        } else {
            WorkOutcomeDecision::HaltWithoutGate
        }
    }

    /// Closed routing decision for a product-executed gate `Transition` outcome in a gate loop.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum GateRouteDecision {
        /// External gates passed (`GATE_PASS_GUARD`); advance through `GatePass` to task exit.
        AdvanceToTaskExit,
        /// External gates failed (`GATE_FAIL_GUARD`) before the final attempt; retry with feedback `Context`.
        RetryNextAttempt(TaskTryNumber),
        /// External gates failed (`GATE_FAIL_GUARD`) on the final bounded attempt; halt without unblocking dependents.
        HaltExhausted,
        /// Gate emitted an unrecognized `GuardTag`; halt without unblocking dependents.
        HaltUnmatched,
    }

    /// Classify a product-executed gate `Transition` outcome for `attempt` against the
    /// compiled unrolled gate-loop guards.
    #[inline]
    #[must_use]
    pub fn classify_gate_transition_outcome(
        attempt: TaskAttempt,
        outcome: GuardTag,
    ) -> (out: GateRouteDecision)
        ensures
            (outcome@ == PLAN_GATE_PASS_GUARD_RAW)
                <==> (out == GateRouteDecision::AdvanceToTaskExit),
            (outcome@ == PLAN_GATE_FAIL_GUARD_RAW
                && attempt.spec_try_number()@ < attempt.spec_max_tries()@)
                ==> match out {
                    GateRouteDecision::RetryNextAttempt(next) => {
                        next@ == attempt.spec_try_number()@ + 1
                    }
                    _ => false,
                },
            (outcome@ == PLAN_GATE_FAIL_GUARD_RAW
                && attempt.spec_try_number()@ == attempt.spec_max_tries()@)
                <==> (out == GateRouteDecision::HaltExhausted),
            (outcome@ != PLAN_GATE_PASS_GUARD_RAW && outcome@ != PLAN_GATE_FAIL_GUARD_RAW)
                <==> (out == GateRouteDecision::HaltUnmatched),
    {
        let raw = outcome.as_u16();
        if raw == PLAN_GATE_PASS_GUARD_RAW {
            GateRouteDecision::AdvanceToTaskExit
        } else if raw == PLAN_GATE_FAIL_GUARD_RAW {
            match attempt.next_try() {
                Some(next) => GateRouteDecision::RetryNextAttempt(*next.try_number()),
                None => GateRouteDecision::HaltExhausted,
            }
        } else {
            GateRouteDecision::HaltUnmatched
        }
    }

    /// Maximum UTF-8 byte length permitted in a `dag-chart` `gh_pull_request`
    /// reference (`owner/repository#number`).
    pub(crate) const MAX_GH_PULL_REQUEST_BYTES: usize = 256;

    /// Specification predicate: `true` when `b` is an ASCII byte permitted in a
    /// GitHub owner or repository slug (`[A-Za-z0-9._-]`).
    pub(crate) open spec fn spec_is_gh_slug_byte(b: u8) -> bool {
        (b'a' <= b && b <= b'z')
            || (b'A' <= b && b <= b'Z')
            || (b'0' <= b && b <= b'9')
            || b == b'-'
            || b == b'.'
            || b == b'_'
    }

    /// Specification predicate: `true` when `bytes[lo..hi]` is a valid non-empty
    /// GitHub owner or repository slug (not `"."` or `".."`, every byte in
    /// `[A-Za-z0-9._-]`).
    pub(crate) open spec fn spec_is_gh_slug(bytes: Seq<u8>, lo: int, hi: int) -> bool {
        0 <= lo
            && lo < hi
            && hi <= bytes.len()
            && !(hi - lo == 1 && bytes[lo] == b'.')
            && !(hi - lo == 2 && bytes[lo] == b'.' && bytes[lo + 1] == b'.')
            && forall|i: int| lo <= i < hi ==> spec_is_gh_slug_byte(#[trigger] bytes[i])
    }

    /// Specification predicate: `true` when `bytes[lo..hi]` is a positive decimal
    /// ASCII pull-request number (non-empty ASCII digits with at least one
    /// non-zero digit).
    pub(crate) open spec fn spec_is_positive_ascii_digits(bytes: Seq<u8>, lo: int, hi: int) -> bool {
        0 <= lo
            && lo < hi
            && hi <= bytes.len()
            && (forall|i: int| lo <= i < hi ==> (b'0' <= #[trigger] bytes[i] && bytes[i] <= b'9'))
            && (exists|i: int| lo <= i < hi && #[trigger] bytes[i] != b'0')
    }

    /// Specification predicate: `true` when `bytes` splits cleanly at `(slash, hash)`
    /// into `owner/repository#number`.
    pub(crate) open spec fn spec_valid_gh_pull_request_at(
        bytes: Seq<u8>,
        slash: int,
        hash: int,
    ) -> bool {
        0 < slash
            && slash + 1 < hash
            && hash + 1 < bytes.len()
            && bytes[slash] == b'/'
            && bytes[hash] == b'#'
            && spec_is_gh_slug(bytes, 0, slash)
            && spec_is_gh_slug(bytes, slash + 1, hash)
            && spec_is_positive_ascii_digits(bytes, hash + 1, bytes.len() as int)
    }

    /// Specification predicate: `true` when `bytes` is a bounded (`<= 256` bytes)
    /// `owner/repository#number` GitHub pull-request reference matching `dag-chart`.
    pub(crate) open spec fn spec_valid_gh_pull_request(bytes: Seq<u8>) -> bool {
        bytes.len() <= MAX_GH_PULL_REQUEST_BYTES
            && exists|slash: int, hash: int|
                #[trigger] spec_valid_gh_pull_request_at(bytes, slash, hash)
    }

    /// Executable byte predicate matching [`spec_is_gh_slug_byte`].
    #[inline]
    const fn is_gh_slug_byte(b: u8) -> (out: bool)
        ensures
            out == spec_is_gh_slug_byte(b),
    {
        (b'a' <= b && b <= b'z')
            || (b'A' <= b && b <= b'Z')
            || (b'0' <= b && b <= b'9')
            || b == b'-'
            || b == b'.'
            || b == b'_'
    }

    /// Validate that `bytes[lo..hi]` (already proven to contain only slug bytes)
    /// is non-empty and neither `"."` nor `".."`.
    #[inline]
    fn is_valid_gh_slug_slice(bytes: &[u8], lo: usize, hi: usize) -> (out: bool)
        requires
            lo <= hi <= bytes@.len(),
            forall|i: int| lo <= i < hi ==> spec_is_gh_slug_byte(#[trigger] bytes@[i]),
        ensures
            out == spec_is_gh_slug(bytes@, lo as int, hi as int),
    {
        let len = hi - lo;
        if len == 0 {
            return false;
        }
        if len == 1 && bytes[lo] == b'.' {
            return false;
        }
        if len == 2 && bytes[lo] == b'.' && bytes[lo + 1] == b'.' {
            return false;
        }
        true
    }

    /// Validate a bounded (`<= 256` bytes) `dag-chart` `gh_pull_request` byte
    /// slice matching `owner/repository#number` with a positive decimal number.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "Verus proof blocks establishing exact biconditional equivalence expand the line span"
    )]
    #[expect(
        clippy::manual_range_contains,
        reason = "Verus exec proof uses direct byte range comparisons instead of RangeInclusive::contains"
    )]
    pub(crate) fn is_valid_gh_pull_request_bytes(bytes: &[u8]) -> (out: bool)
        ensures
            out == spec_valid_gh_pull_request(bytes@),
    {
        if bytes.len() > MAX_GH_PULL_REQUEST_BYTES {
            return false;
        }

        let mut slash: usize = 0;
        while slash < bytes.len() && is_gh_slug_byte(bytes[slash])
            invariant
                slash <= bytes@.len(),
                forall|i: int| 0 <= i < slash ==> spec_is_gh_slug_byte(#[trigger] bytes@[i]),
            decreases bytes@.len() - slash,
        {
            slash += 1;
        }

        if slash == bytes.len() || bytes[slash] != b'/' {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        }
                    }
                };
            }
            return false;
        }

        if !is_valid_gh_slug_slice(bytes, 0, slash) {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        }
                    }
                };
            }
            return false;
        }

        let mut hash: usize = slash + 1;
        while hash < bytes.len() && is_gh_slug_byte(bytes[hash])
            invariant
                slash < bytes@.len(),
                slash + 1 <= hash <= bytes@.len(),
                bytes@[slash as int] == b'/',
                spec_is_gh_slug(bytes@, 0, slash as int),
                forall|i: int| (slash + 1) <= i < hash ==> spec_is_gh_slug_byte(#[trigger] bytes@[i]),
            decreases bytes@.len() - hash,
        {
            hash += 1;
        }

        if hash == bytes.len() || bytes[hash] != b'#' {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        } else if h < hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[h]));
                        } else if h > hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[hash as int]));
                        }
                    }
                };
            }
            return false;
        }

        if !is_valid_gh_slug_slice(bytes, slash + 1, hash) {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        } else if h < hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[h]));
                        } else if h > hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[hash as int]));
                        }
                    }
                };
            }
            return false;
        }

        let mut k: usize = hash + 1;
        let mut has_nonzero = false;
        while k < bytes.len()
            invariant
                slash < hash < bytes@.len(),
                hash + 1 <= k <= bytes@.len(),
                bytes@[slash as int] == b'/',
                bytes@[hash as int] == b'#',
                spec_is_gh_slug(bytes@, 0, slash as int),
                spec_is_gh_slug(bytes@, slash as int + 1, hash as int),
                forall|i: int| (hash + 1) <= i < k ==> (b'0' <= #[trigger] bytes@[i] && bytes@[i] <= b'9'),
                has_nonzero <==> (exists|i: int| (hash + 1) <= i < k && #[trigger] bytes@[i] != b'0'),
            decreases bytes@.len() - k,
        {
            let b = bytes[k];
            if b < b'0' || b > b'9' {
                proof {
                    assert forall|s: int, h: int|
                        !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                        if spec_valid_gh_pull_request_at(bytes@, s, h) {
                            if s < slash as int {
                                assert(spec_is_gh_slug_byte(bytes@[s]));
                            } else if s > slash as int {
                                assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                            } else if h < hash as int {
                                assert(spec_is_gh_slug_byte(bytes@[h]));
                            } else if h > hash as int {
                                assert(spec_is_gh_slug_byte(bytes@[hash as int]));
                            } else {
                                assert(b'0' <= bytes@[k as int] && bytes@[k as int] <= b'9');
                            }
                        }
                    };
                }
                return false;
            }
            if b != b'0' {
                has_nonzero = true;
            }
            k += 1;
        }

        if !has_nonzero {
            proof {
                assert forall|s: int, h: int|
                    !#[trigger] spec_valid_gh_pull_request_at(bytes@, s, h) by {
                    if spec_valid_gh_pull_request_at(bytes@, s, h) {
                        if s < slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[s]));
                        } else if s > slash as int {
                            assert(spec_is_gh_slug_byte(bytes@[slash as int]));
                        } else if h < hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[h]));
                        } else if h > hash as int {
                            assert(spec_is_gh_slug_byte(bytes@[hash as int]));
                        } else {
                            let nz = choose|i: int|
                                (hash + 1) <= i < bytes@.len() && #[trigger] bytes@[i] != b'0';
                            assert((hash + 1) <= nz < k && bytes@[nz] != b'0');
                        }
                    }
                };
            }
            return false;
        }

        proof {
            assert(spec_valid_gh_pull_request_at(bytes@, slash as int, hash as int));
        }
        true
    }

    /// Specification predicate: `true` when `cp` is a Unicode control character
    /// (`Cc`: C0 `U+0000..=U+001F`, DEL `U+007F`, or C1 `U+0080..=U+009F`,
    /// which includes `U+0085` NEXT LINE).
    pub open spec fn spec_is_unicode_control(cp: u32) -> bool {
        cp <= 0x001F || (0x007F <= cp && cp <= 0x009F)
    }

    /// Specification predicate: `true` when `cp` is a Unicode line or paragraph
    /// separator (`U+0085` NEXT LINE, `U+2028` LINE SEPARATOR, or `U+2029`
    /// PARAGRAPH SEPARATOR).
    pub open spec fn spec_is_unicode_line_separator(cp: u32) -> bool {
        cp == 0x0085 || cp == 0x2028 || cp == 0x2029
    }

    /// Specification predicate: `true` when `cp` is a Unicode `Bidi_Control`
    /// formatting character (`U+061C` ALM, `U+200E` LRM, `U+200F` RLM,
    /// `U+202A..=U+202E` LRE/RLE/PDF/LRO/RLO, or `U+2066..=U+2069`
    /// LRI/RLI/FSI/PDI).
    pub open spec fn spec_is_unicode_bidi_control(cp: u32) -> bool {
        cp == 0x061C
            || cp == 0x200E
            || cp == 0x200F
            || (0x202A <= cp && cp <= 0x202E)
            || (0x2066 <= cp && cp <= 0x2069)
    }

    /// Specification predicate: `true` when `cp` is a valid Unicode scalar value
    /// permitted in single-line user-facing plan text (neither a Unicode control
    /// character, line or paragraph separator, nor `Bidi_Control` character).
    pub open spec fn spec_is_safe_unicode_scalar(cp: u32) -> bool {
        vstd::utf8::is_scalar(cp)
            && !spec_is_unicode_control(cp)
            && !spec_is_unicode_line_separator(cp)
            && !spec_is_unicode_bidi_control(cp)
    }

    /// Specification predicate: `true` when every `char` in `chars` satisfies
    /// [`spec_is_safe_unicode_scalar`].
    pub open spec fn spec_chars_safe_unicode_line(chars: Seq<char>) -> bool {
        forall|i: int|
            0 <= i < chars.len() ==> spec_is_safe_unicode_scalar((#[trigger] chars[i]) as u32)
    }

    /// Specification predicate: `true` when `bytes` is valid UTF-8 whose decoded
    /// scalar sequence satisfies [`spec_chars_safe_unicode_line`].
    pub open spec fn spec_bytes_safe_unicode_line(bytes: Seq<u8>) -> bool {
        vstd::utf8::valid_utf8(bytes)
            && spec_chars_safe_unicode_line(vstd::utf8::decode_utf8(bytes))
    }

    proof fn lemma_utf8_width1_scalar(b0: u8)
        requires
            b0 <= 0x7F,
        ensures
            vstd::utf8::codepoint_width_1(b0) == b0 as u32,
    {
        assert(((b0 & 0x7Fu8) as u32) == b0 as u32) by (bit_vector)
            requires
                b0 <= 0x7Fu8;
    }

    proof fn lemma_utf8_width2_scalar(b0: u8, b1: u8)
        requires
            0xC0 <= b0 && b0 <= 0xDF,
            0x80 <= b1 && b1 <= 0xBF,
        ensures
            vstd::utf8::codepoint_width_2(b0, b1) <= 0x07FF,
            (0x80 <= vstd::utf8::codepoint_width_2(b0, b1)) <==> (0xC2 <= b0),
            (0x80 <= vstd::utf8::codepoint_width_2(b0, b1)
                && vstd::utf8::codepoint_width_2(b0, b1) <= 0x009F)
                <==> (b0 == 0xC2 && b1 <= 0x9F),
            (vstd::utf8::codepoint_width_2(b0, b1) == 0x061C) <==> (b0 == 0xD8 && b1 == 0x9C),
    {
        assert(
            ((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32)) <= 0x07FFu32
                && ((0x80u32 <= ((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32)))
                    <==> (0xC2u8 <= b0))
                && ((0x80u32 <= ((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32))
                    && ((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32)) <= 0x009Fu32)
                    <==> (b0 == 0xC2u8 && b1 <= 0x9Fu8))
                && ((((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32)) == 0x061Cu32)
                    <==> (b0 == 0xD8u8 && b1 == 0x9Cu8))
        ) by (bit_vector)
            requires
                0xC0u8 <= b0 && b0 <= 0xDFu8,
                0x80u8 <= b1 && b1 <= 0xBFu8;
    }

    proof fn lemma_utf8_width3_scalar(b0: u8, b1: u8, b2: u8)
        requires
            0xE0 <= b0 && b0 <= 0xEF,
            0x80 <= b1 && b1 <= 0xBF,
            0x80 <= b2 && b2 <= 0xBF,
        ensures
            vstd::utf8::codepoint_width_3(b0, b1, b2) <= 0xFFFF,
            (0x0800 <= vstd::utf8::codepoint_width_3(b0, b1, b2)) <==> !(b0 == 0xE0 && b1 < 0xA0),
            (0xD800 <= vstd::utf8::codepoint_width_3(b0, b1, b2)
                && vstd::utf8::codepoint_width_3(b0, b1, b2) <= 0xDFFF)
                <==> (b0 == 0xED && b1 >= 0xA0),
            (vstd::utf8::codepoint_width_3(b0, b1, b2) == 0x200E)
                <==> (b0 == 0xE2 && b1 == 0x80 && b2 == 0x8E),
            (vstd::utf8::codepoint_width_3(b0, b1, b2) == 0x200F)
                <==> (b0 == 0xE2 && b1 == 0x80 && b2 == 0x8F),
            (0x2028 <= vstd::utf8::codepoint_width_3(b0, b1, b2)
                && vstd::utf8::codepoint_width_3(b0, b1, b2) <= 0x202E)
                <==> (b0 == 0xE2 && b1 == 0x80 && 0xA8 <= b2 && b2 <= 0xAE),
            (0x2066 <= vstd::utf8::codepoint_width_3(b0, b1, b2)
                && vstd::utf8::codepoint_width_3(b0, b1, b2) <= 0x2069)
                <==> (b0 == 0xE2 && b1 == 0x81 && 0xA6 <= b2 && b2 <= 0xA9),
    {
        assert(
            (((((b0 & 0x0Fu8) as u32) << 12)
                | (((b1 & 0x3Fu8) as u32) << 6)
                | ((b2 & 0x3Fu8) as u32)) <= 0xFFFFu32)
                && ((0x0800u32
                    <= ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32)))
                    <==> !(b0 == 0xE0u8 && b1 < 0xA0u8))
                && ((0xD800u32
                    <= ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32))
                    && ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32)) <= 0xDFFFu32)
                    <==> (b0 == 0xEDu8 && b1 >= 0xA0u8))
                && ((((((b0 & 0x0Fu8) as u32) << 12)
                    | (((b1 & 0x3Fu8) as u32) << 6)
                    | ((b2 & 0x3Fu8) as u32)) == 0x200Eu32)
                    <==> (b0 == 0xE2u8 && b1 == 0x80u8 && b2 == 0x8Eu8))
                && ((((((b0 & 0x0Fu8) as u32) << 12)
                    | (((b1 & 0x3Fu8) as u32) << 6)
                    | ((b2 & 0x3Fu8) as u32)) == 0x200Fu32)
                    <==> (b0 == 0xE2u8 && b1 == 0x80u8 && b2 == 0x8Fu8))
                && ((0x2028u32
                    <= ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32))
                    && ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32)) <= 0x202Eu32)
                    <==> (b0 == 0xE2u8 && b1 == 0x80u8 && 0xA8u8 <= b2 && b2 <= 0xAEu8))
                && ((0x2066u32
                    <= ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32))
                    && ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32)) <= 0x2069u32)
                    <==> (b0 == 0xE2u8 && b1 == 0x81u8 && 0xA6u8 <= b2 && b2 <= 0xA9u8))
        ) by (bit_vector)
            requires
                0xE0u8 <= b0 && b0 <= 0xEFu8,
                0x80u8 <= b1 && b1 <= 0xBFu8,
                0x80u8 <= b2 && b2 <= 0xBFu8;
    }

    proof fn lemma_utf8_width4_scalar(b0: u8, b1: u8, b2: u8, b3: u8)
        requires
            0xF0 <= b0 && b0 <= 0xF7,
            0x80 <= b1 && b1 <= 0xBF,
            0x80 <= b2 && b2 <= 0xBF,
            0x80 <= b3 && b3 <= 0xBF,
        ensures
            (0x1_0000 <= vstd::utf8::codepoint_width_4(b0, b1, b2, b3)
                && vstd::utf8::codepoint_width_4(b0, b1, b2, b3) <= 0x10_FFFF)
                <==> (b0 <= 0xF4 && !(b0 == 0xF0 && b1 < 0x90) && !(b0 == 0xF4 && b1 >= 0x90)),
    {
        assert(
            (0x1_0000u32
                <= ((((b0 & 0x07u8) as u32) << 18)
                    | (((b1 & 0x3Fu8) as u32) << 12)
                    | (((b2 & 0x3Fu8) as u32) << 6)
                    | ((b3 & 0x3Fu8) as u32))
                && ((((b0 & 0x07u8) as u32) << 18)
                    | (((b1 & 0x3Fu8) as u32) << 12)
                    | (((b2 & 0x3Fu8) as u32) << 6)
                    | ((b3 & 0x3Fu8) as u32)) <= 0x10_FFFFu32)
                <==> (b0 <= 0xF4u8
                    && !(b0 == 0xF0u8 && b1 < 0x90u8)
                    && !(b0 == 0xF4u8 && b1 >= 0x90u8))
        ) by (bit_vector)
            requires
                0xF0u8 <= b0 && b0 <= 0xF7u8,
                0x80u8 <= b1 && b1 <= 0xBFu8,
                0x80u8 <= b2 && b2 <= 0xBFu8,
                0x80u8 <= b3 && b3 <= 0xBFu8;
    }

    proof fn lemma_safe_unicode_line_step(bytes: Seq<u8>)
        ensures
            bytes.len() > 0 ==> (
                spec_bytes_safe_unicode_line(bytes) <==> (
                    vstd::utf8::valid_first_scalar(bytes)
                    && spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(bytes))
                    && spec_bytes_safe_unicode_line(vstd::utf8::pop_first_scalar(bytes))
                )
            ),
    {
        if bytes.len() > 0 && vstd::utf8::valid_first_scalar(bytes) {
            let b0 = bytes[0];
            if b0 <= 0x7F {
                lemma_utf8_width1_scalar(b0);
            } else if 0xC0 <= b0 && b0 <= 0xDF {
                lemma_utf8_width2_scalar(b0, bytes[1]);
            } else if 0xE0 <= b0 && b0 <= 0xEF {
                lemma_utf8_width3_scalar(b0, bytes[1], bytes[2]);
            } else {
                lemma_utf8_width4_scalar(b0, bytes[1], bytes[2], bytes[3]);
            }
            let cp = vstd::utf8::decode_first_scalar(bytes);
            assert(vstd::utf8::is_scalar(cp));
            let rest = vstd::utf8::pop_first_scalar(bytes);
            assert(vstd::utf8::valid_utf8(bytes) <==> vstd::utf8::valid_utf8(rest));
            if vstd::utf8::valid_utf8(bytes) {
                let first_char = cp as char;
                assert(first_char as u32 == cp);
                let decoded = vstd::utf8::decode_utf8(bytes);
                let rest_decoded = vstd::utf8::decode_utf8(rest);
                assert(decoded =~= vstd::prelude::seq![first_char] + rest_decoded);
                if spec_chars_safe_unicode_line(decoded) {
                    assert(decoded[0] == first_char);
                    assert(spec_is_safe_unicode_scalar(cp));
                    assert forall|i: int| 0 <= i < rest_decoded.len() implies
                        spec_is_safe_unicode_scalar((#[trigger] rest_decoded[i]) as u32) by {
                        assert(decoded[i + 1] == rest_decoded[i]);
                    };
                }
                if spec_is_safe_unicode_scalar(cp) && spec_chars_safe_unicode_line(rest_decoded) {
                    assert forall|i: int| 0 <= i < decoded.len() implies
                        spec_is_safe_unicode_scalar((#[trigger] decoded[i]) as u32) by {
                        if i == 0 {
                            assert(decoded[0] == first_char);
                        } else {
                            assert(decoded[i] == rest_decoded[i - 1]);
                        }
                    };
                }
            }
        }
    }

    /// Executable helper checking whether `b` is a UTF-8 continuation byte (`0x80..=0xBF`).
    #[inline]
    const fn is_utf8_continuation(b: u8) -> (out: bool)
        ensures
            out == vstd::utf8::is_continuation_byte(b),
    {
        matches!(b, 0x80..=0xBF)
    }

    /// Decode and validate the leading UTF-8 scalar at `bytes[i..]`, returning
    /// its UTF-8 byte width (`1..=4`) when it is a valid, safe single-line
    /// Unicode scalar, or `0` when invalid or disallowed.
    #[expect(
        clippy::too_many_lines,
        reason = "Verus proof blocks establishing exact UTF-8 and scalar biconditional equivalence expand the line span"
    )]
    fn safe_unicode_scalar_width(bytes: &[u8], i: usize) -> (width: usize)
        requires
            i < bytes@.len(),
        ensures
            width <= bytes@.len() - i,
            (width > 0) <==> (
                vstd::utf8::valid_first_scalar(bytes@.subrange(i as int, bytes@.len() as int))
                && spec_is_safe_unicode_scalar(
                    vstd::utf8::decode_first_scalar(
                        bytes@.subrange(i as int, bytes@.len() as int)
                    )
                )
            ),
            width > 0 ==> width == vstd::utf8::length_of_first_scalar(
                bytes@.subrange(i as int, bytes@.len() as int)
            ),
    {
        let len = bytes.len();
        let ghost rem = bytes@.subrange(i as int, len as int);
        proof {
            assert(rem.len() == (len - i) as int);
            assert(rem[0] == bytes@[i as int]);
        }
        let b0 = bytes[i];
        match b0 {
            0x20..=0x7E => {
                proof {
                    lemma_utf8_width1_scalar(b0);
                    assert(vstd::utf8::valid_first_scalar(rem));
                    assert(vstd::utf8::length_of_first_scalar(rem) == 1);
                    assert(vstd::utf8::decode_first_scalar(rem) == b0 as u32);
                    assert(spec_is_safe_unicode_scalar(b0 as u32));
                }
                1
            }
            0xC2..=0xDF => {
                if len - i < 2 {
                    return 0;
                }
                let b1 = bytes[i + 1];
                if !is_utf8_continuation(b1) {
                    return 0;
                }
                proof {
                    assert(rem[1] == b1);
                    lemma_utf8_width2_scalar(b0, b1);
                }
                if matches!((b0, b1), (0xC2, 0x80..=0x9F) | (0xD8, 0x9C)) {
                    return 0;
                }
                proof {
                    assert(vstd::utf8::valid_first_scalar(rem));
                    assert(vstd::utf8::length_of_first_scalar(rem) == 2);
                    assert(spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(rem)));
                }
                2
            }
            0xE0..=0xEF => {
                if len - i < 3 {
                    return 0;
                }
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                if !is_utf8_continuation(b1) || !is_utf8_continuation(b2) {
                    return 0;
                }
                proof {
                    assert(rem[1] == b1);
                    assert(rem[2] == b2);
                    lemma_utf8_width3_scalar(b0, b1, b2);
                }
                if matches!(
                    (b0, b1, b2),
                    (0xE0, 0x80..=0x9F, _)
                        | (0xED, 0xA0..=0xBF, _)
                        | (0xE2, 0x80, 0x8E | 0x8F | 0xA8..=0xAE)
                        | (0xE2, 0x81, 0xA6..=0xA9)
                ) {
                    return 0;
                }
                proof {
                    assert(vstd::utf8::valid_first_scalar(rem));
                    assert(vstd::utf8::length_of_first_scalar(rem) == 3);
                    assert(spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(rem)));
                }
                3
            }
            0xF0..=0xF4 => {
                if len - i < 4 {
                    return 0;
                }
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                let b3 = bytes[i + 3];
                if !is_utf8_continuation(b1)
                    || !is_utf8_continuation(b2)
                    || !is_utf8_continuation(b3)
                {
                    return 0;
                }
                proof {
                    assert(rem[1] == b1);
                    assert(rem[2] == b2);
                    assert(rem[3] == b3);
                    lemma_utf8_width4_scalar(b0, b1, b2, b3);
                }
                if matches!((b0, b1), (0xF0, 0x80..=0x8F) | (0xF4, 0x90..=0xBF)) {
                    return 0;
                }
                proof {
                    assert(vstd::utf8::valid_first_scalar(rem));
                    assert(vstd::utf8::length_of_first_scalar(rem) == 4);
                    assert(spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(rem)));
                }
                4
            }
            _ => {
                proof {
                    if b0 <= 0x7F {
                        lemma_utf8_width1_scalar(b0);
                        assert(!spec_is_safe_unicode_scalar(b0 as u32));
                    } else if 0xC0 <= b0 && b0 <= 0xC1 {
                        if rem.len() >= 2 && vstd::utf8::is_continuation_byte(rem[1]) {
                            lemma_utf8_width2_scalar(b0, rem[1]);
                            assert(!vstd::utf8::valid_first_scalar(rem));
                        }
                    } else if 0xF5 <= b0 && b0 <= 0xF7 {
                        if rem.len() >= 4
                            && vstd::utf8::is_continuation_byte(rem[1])
                            && vstd::utf8::is_continuation_byte(rem[2])
                            && vstd::utf8::is_continuation_byte(rem[3])
                        {
                            lemma_utf8_width4_scalar(b0, rem[1], rem[2], rem[3]);
                            assert(!vstd::utf8::valid_first_scalar(rem));
                        }
                    }
                }
                0
            }
        }
    }

    proof fn lemma_safe_unicode_line_advance(bytes: Seq<u8>, i: int, width: int)
        ensures
            (0 <= i < bytes.len()
                && 0 < width <= bytes.len() - i
                && vstd::utf8::valid_first_scalar(bytes.subrange(i, bytes.len() as int))
                && vstd::utf8::length_of_first_scalar(bytes.subrange(i, bytes.len() as int))
                    == width
                && spec_is_safe_unicode_scalar(
                    vstd::utf8::decode_first_scalar(bytes.subrange(i, bytes.len() as int)),
                )) ==> (spec_bytes_safe_unicode_line(bytes.subrange(i, bytes.len() as int))
                <==> spec_bytes_safe_unicode_line(bytes.subrange(i + width, bytes.len() as int))),
    {
        if 0 <= i < bytes.len()
            && 0 < width <= bytes.len() - i
            && vstd::utf8::valid_first_scalar(bytes.subrange(i, bytes.len() as int))
            && vstd::utf8::length_of_first_scalar(bytes.subrange(i, bytes.len() as int)) == width
            && spec_is_safe_unicode_scalar(
                vstd::utf8::decode_first_scalar(bytes.subrange(i, bytes.len() as int)),
            )
        {
            let rem = bytes.subrange(i, bytes.len() as int);
            lemma_safe_unicode_line_step(rem);
            assert(
                vstd::utf8::pop_first_scalar(rem)
                    =~= bytes.subrange(i + width, bytes.len() as int)
            );
        }
    }

    /// Validate that raw `bytes` form valid UTF-8 whose every Unicode scalar is
    /// permitted in single-line user-facing plan text:
    ///
    /// - Accepts all printable ASCII (`U+0020..=U+007E`) and valid non-ASCII
    ///   Unicode letters, digits, punctuation, symbols, and marks.
    /// - Rejects invalid UTF-8 sequences, all Unicode control characters
    ///   (C0 `U+0000..=U+001F`, DEL `U+007F`, C1 `U+0080..=U+009F` including
    ///   `U+0085` NEXT LINE), Unicode line and paragraph separators (`U+2028`,
    ///   `U+2029`), and all Unicode `Bidi_Control` formatting characters
    ///   (`U+061C`, `U+200E`, `U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`).
    #[must_use]
    pub fn is_safe_unicode_line_bytes(bytes: &[u8]) -> (out: bool)
        ensures
            out <==> spec_bytes_safe_unicode_line(bytes@),
    {
        let len = bytes.len();
        let mut i: usize = 0;
        proof {
            assert(bytes@.subrange(0, len as int) =~= bytes@);
        }
        for _step in 0..len
            invariant
                len == bytes@.len(),
                0 <= i <= len,
                _step <= i,
                spec_bytes_safe_unicode_line(bytes@)
                    <==> spec_bytes_safe_unicode_line(bytes@.subrange(i as int, len as int)),
            ensures
                i == len,
        {
            if i == len {
                break;
            }
            let width = safe_unicode_scalar_width(bytes, i);
            if width == 0 {
                proof {
                    lemma_safe_unicode_line_step(bytes@.subrange(i as int, len as int));
                }
                return false;
            }
            proof {
                lemma_safe_unicode_line_advance(bytes@, i as int, width as int);
            }
            i += width;
        }
        proof {
            let tail = bytes@.subrange(len as int, len as int);
            assert(tail.len() == 0);
            assert(vstd::utf8::valid_utf8(tail));
            assert(vstd::utf8::decode_utf8(tail).len() == 0);
            assert(spec_bytes_safe_unicode_line(tail));
        }
        true
    }

    /// Validate that UTF-8 string slice `s` contains only safe single-line
    /// Unicode scalars (proving exact biconditional equivalence with
    /// `spec_chars_safe_unicode_line`).
    #[inline]
    #[must_use]
    pub fn is_safe_unicode_line(s: &str) -> (out: bool)
        ensures
            out <==> spec_chars_safe_unicode_line(s@),
    {
        let bytes = s.as_bytes();
        proof {
            vstd::utf8::encode_utf8_valid_utf8(s@);
            vstd::utf8::encode_utf8_decode_utf8(s@);
        }
        is_safe_unicode_line_bytes(bytes)
    }

    /// Proof that [`spec_is_safe_unicode_scalar`] rejects every C0 control,
    /// DEL, C1 control (including `U+0085` NEXT LINE), `U+2028` LINE SEPARATOR,
    /// `U+2029` PARAGRAPH SEPARATOR, and every Unicode `Bidi_Control` scalar
    /// (`U+061C`, `U+200E`, `U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`).
    pub proof fn lemma_safe_unicode_scalar_rejects_unsafe_classes(cp: u32)
        ensures
            cp <= 0x001F ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x007F ==> !spec_is_safe_unicode_scalar(cp),
            (0x0080 <= cp && cp <= 0x009F) ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x0085 ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x2028 ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x2029 ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x061C ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x200E ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x200F ==> !spec_is_safe_unicode_scalar(cp),
            (0x202A <= cp && cp <= 0x202E) ==> !spec_is_safe_unicode_scalar(cp),
            (0x2066 <= cp && cp <= 0x2069) ==> !spec_is_safe_unicode_scalar(cp),
    {
    }

    /// Proof that [`spec_is_safe_unicode_scalar`] accepts all printable ASCII
    /// (`U+0020..=U+007E`) and representative Unicode letters across scripts
    /// (Latin-1 `ö`/`ß`/`ü`/`é`, Greek `Ω`, Cyrillic `Д`, Hebrew `א`, Arabic
    /// `ع`, CJK `日`, Hangul `한`, and supplementary-plane `😀`).
    pub proof fn lemma_safe_unicode_scalar_accepts_printable_ascii_and_letters(cp: u32)
        ensures
            (0x0020 <= cp && cp <= 0x007E) ==> spec_is_safe_unicode_scalar(cp),
            spec_is_safe_unicode_scalar(0x00DF),
            spec_is_safe_unicode_scalar(0x00E9),
            spec_is_safe_unicode_scalar(0x00F6),
            spec_is_safe_unicode_scalar(0x00FC),
            spec_is_safe_unicode_scalar(0x03A9),
            spec_is_safe_unicode_scalar(0x0414),
            spec_is_safe_unicode_scalar(0x05D0),
            spec_is_safe_unicode_scalar(0x0639),
            spec_is_safe_unicode_scalar(0x65E5),
            spec_is_safe_unicode_scalar(0xD55C),
            spec_is_safe_unicode_scalar(0x1_F600),
    {
    }

    /// Proof that safe single-line Unicode character sequences are closed under
    /// concatenation and subrange slicing.
    pub proof fn lemma_safe_unicode_line_concat(lhs: Seq<char>, rhs: Seq<char>)
        ensures
            spec_chars_safe_unicode_line(lhs + rhs)
                <==> (spec_chars_safe_unicode_line(lhs) && spec_chars_safe_unicode_line(rhs)),
    {
        let joined = lhs + rhs;
        if spec_chars_safe_unicode_line(joined) {
            assert forall|i: int| 0 <= i < lhs.len() implies
                spec_is_safe_unicode_scalar((#[trigger] lhs[i]) as u32) by {
                assert(joined[i] == lhs[i]);
            };
            assert forall|i: int| 0 <= i < rhs.len() implies
                spec_is_safe_unicode_scalar((#[trigger] rhs[i]) as u32) by {
                assert(joined[lhs.len() + i] == rhs[i]);
            };
        }
        if spec_chars_safe_unicode_line(lhs) && spec_chars_safe_unicode_line(rhs) {
            assert forall|i: int| 0 <= i < joined.len() implies
                spec_is_safe_unicode_scalar((#[trigger] joined[i]) as u32) by {
                if i < lhs.len() {
                    assert(joined[i] == lhs[i]);
                } else {
                    assert(joined[i] == rhs[i - lhs.len()]);
                }
            };
        }
    }
}
