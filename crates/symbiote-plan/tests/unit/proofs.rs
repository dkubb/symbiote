use alloc::vec;
use symbiote_petri::PortKind;

use super::{
    CompiledBudget, CompiledBudgetError, PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES,
    PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS, PLAN_FIRST_TASK_CAP, PlanTopology,
    classify_dependency_ports, compiled_net_budget, is_topologically_ordered, task_capability_raw,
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
            (5, 2, 3, 1, 1, 1),
            (5, 4, 2, 2, 2, 1),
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
            assert!(PlanTopology::try_new(tasks, edges, roots, leaves, max_in, max_out).is_err());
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

    #[cfg(feature = "serde")]
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use super::super::super::{CompactSerializer, PlanTopology};

            #[test]
            fn serializes_as_compact_struct_and_propagates_errors() {
                if let Ok(topo) = PlanTopology::try_new(1, 0, 1, 1, 0, 0) {
                    assert_eq!(
                        serde::Serialize::serialize(&topo, CompactSerializer { fail_at: None })
                            .ok(),
                        Some(6)
                    );
                    for fail in [0, 5, usize::MAX] {
                        assert!(
                            serde::Serialize::serialize(
                                &topo,
                                CompactSerializer { fail_at: Some(fail) }
                            )
                            .is_err()
                        );
                    }
                }
                if let Ok(attempt) = crate::domain::TaskAttempt::try_new(
                    crate::domain::TaskTryNumber::FIRST,
                    crate::domain::MaxTaskTries::DEFAULT,
                ) {
                    assert_eq!(
                        serde::Serialize::serialize(&attempt, CompactSerializer { fail_at: None })
                            .ok(),
                        Some(2)
                    );
                    for fail in [0, 1, usize::MAX] {
                        assert!(
                            serde::Serialize::serialize(
                                &attempt,
                                CompactSerializer { fail_at: Some(fail) }
                            )
                            .is_err()
                        );
                    }
                }
            }
        }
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

    mod worst_case_clean_ticks {
        use super::*;
        use crate::MAX_COMPILED_PLAN_TICKS;

        #[test]
        fn scales_linearly_with_transition_count_up_to_max_compiled_plan_ticks() {
            let single = CompiledBudget::try_new(2, 1, 0, 0);
            assert_eq!(single.map(CompiledBudget::worst_case_clean_ticks), Ok(5));

            let hundred_tasks = CompiledBudget::try_new(104, 102, 1, 1);
            assert_eq!(hundred_tasks.map(CompiledBudget::worst_case_clean_ticks), Ok(409));

            let max_chain = CompiledBudget::try_new(1024, 1023, 0, 0);
            assert_eq!(max_chain.map(CompiledBudget::worst_case_clean_ticks), Ok(4_093));
            assert_eq!(MAX_COMPILED_PLAN_TICKS, 4_097);
        }

        #[test]
        fn covers_topology_inconsistent_clauses_degree_caps_and_topological_range_edges() {
            // tasks == 0 invalid clauses
            for (tasks, edges, roots, leaves, max_in, max_out) in [
                (0, 1, 0, 0, 0, 0),
                (0, 0, 1, 0, 0, 0),
                (0, 0, 0, 1, 0, 0),
                (0, 0, 0, 0, 1, 0),
                (0, 0, 0, 0, 0, 1),
                // edges == 0 invalid clauses
                (2, 0, 1, 2, 0, 0),
                (2, 0, 2, 1, 0, 0),
                (2, 0, 2, 2, 1, 0),
                (2, 0, 2, 2, 0, 1),
                // edges > 0 degree/edge-bound clauses
                (3, 2, 1, 1, 3, 1),
                (4, 1, 1, 1, 2, 1),
                (3, 2, 1, 1, 1, 3),
                (4, 1, 1, 1, 1, 2),
                (4, 2, 1, 1, 1, 1),
                (4, 3, 1, 2, 2, 1),
                (4, 3, 2, 1, 1, 2),
                (4, 3, 1, 1, 2, 3),
                (4, 3, 1, 1, 3, 2),
            ] {
                assert!(
                    PlanTopology::try_new(tasks, edges, roots, leaves, max_in, max_out).is_err()
                );
            }
            // compiled_net_budget rejects max_in_degree > 64 and max_out_degree > 64
            let high_in = PlanTopology::try_new(66, 65, 65, 1, 65, 1);
            assert!(high_in.is_ok());
            if let Ok(topo) = high_in {
                assert_eq!(compiled_net_budget(topo), None);
            }
            let high_out = PlanTopology::try_new(66, 65, 1, 65, 1, 65);
            assert!(high_out.is_ok());
            if let Ok(topo) = high_out {
                assert_eq!(compiled_net_budget(topo), None);
            }
            // is_topologically_ordered out-of-range indices and left-half failure
            assert!(!is_topologically_ordered(&[0, 1], &[(2, 1)]));
            assert!(!is_topologically_ordered(&[0, 1], &[(0, 2)]));
            assert!(!is_topologically_ordered(&[1, 0, 2], &[(0, 1), (1, 2)]));
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use super::super::super::{CompactSerializer, CompiledBudget};

            #[test]
            fn serializes_as_compact_struct_and_propagates_errors() {
                if let Ok(budget) = CompiledBudget::try_new(2, 1, 0, 0) {
                    assert_eq!(
                        serde::Serialize::serialize(&budget, CompactSerializer { fail_at: None })
                            .ok(),
                        Some(4)
                    );
                    for fail in [0, 3, usize::MAX] {
                        assert!(
                            serde::Serialize::serialize(
                                &budget,
                                CompactSerializer { fail_at: Some(fail) }
                            )
                            .is_err()
                        );
                    }
                }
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

mod gate_loop_proofs {
    use symbiote_petri::GuardTag;

    use crate::domain::{
        GATE_FAIL_GUARD, GATE_PASS_GUARD, MaxTaskTries, TaskAttempt, TaskTryNumber, WORK_DONE_GUARD,
    };
    use crate::proofs::{
        GateRouteDecision, PLAN_FIRST_GATE_CAP, PLAN_FIRST_GATE_PASS_CAP, PLAN_LAST_GATE_CAP,
        PLAN_LAST_GATE_PASS_CAP, WorkOutcomeDecision, classify_gate_transition_outcome,
        classify_work_transition_outcome, gate_capability_raw, gate_pass_capability_raw,
    };

    use super::*;

    #[test]
    fn maps_gate_and_gate_pass_capabilities_and_rejects_overflow() {
        assert_eq!(gate_capability_raw(0), Some(PLAN_FIRST_GATE_CAP));
        assert_eq!(gate_capability_raw(PETRI_MAX_TRANSITIONS - 1), Some(PLAN_LAST_GATE_CAP));
        assert_eq!(gate_capability_raw(PETRI_MAX_TRANSITIONS), None);

        assert_eq!(gate_pass_capability_raw(0), Some(PLAN_FIRST_GATE_PASS_CAP));
        assert_eq!(
            gate_pass_capability_raw(PETRI_MAX_TRANSITIONS - 1),
            Some(PLAN_LAST_GATE_PASS_CAP)
        );
        assert_eq!(gate_pass_capability_raw(PETRI_MAX_TRANSITIONS), None);
    }

    #[test]
    fn classifies_work_and_gate_outcomes_across_attempts() {
        assert_eq!(
            classify_work_transition_outcome(WORK_DONE_GUARD),
            WorkOutcomeDecision::RouteToGate
        );
        assert_eq!(
            classify_work_transition_outcome(GuardTag::const_new::<2>()),
            WorkOutcomeDecision::HaltWithoutGate
        );

        let max2 = MaxTaskTries::try_from_u8(2);
        let t1 = TaskTryNumber::FIRST;
        let t2 = TaskTryNumber::try_from_u8(2);
        if let (Some(max2), Some(t2)) = (max2, t2) {
            if let Ok(a1) = TaskAttempt::try_new(t1, max2) {
                assert_eq!(
                    classify_gate_transition_outcome(a1, GATE_PASS_GUARD),
                    GateRouteDecision::AdvanceToTaskExit
                );
                assert_eq!(
                    classify_gate_transition_outcome(a1, GATE_FAIL_GUARD),
                    GateRouteDecision::RetryNextAttempt(t2)
                );
                assert_eq!(
                    classify_gate_transition_outcome(a1, GuardTag::const_new::<9>()),
                    GateRouteDecision::HaltUnmatched
                );
            }
            if let Ok(a2) = TaskAttempt::try_new(t2, max2) {
                assert_eq!(
                    classify_gate_transition_outcome(a2, GATE_PASS_GUARD),
                    GateRouteDecision::AdvanceToTaskExit
                );
                assert_eq!(
                    classify_gate_transition_outcome(a2, GATE_FAIL_GUARD),
                    GateRouteDecision::HaltExhausted
                );
            }
        }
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

#[cfg(feature = "serde")]
#[derive(Debug)]
struct CompactSerError;

#[cfg(feature = "serde")]
impl core::fmt::Display for CompactSerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("compact ser error")
    }
}

#[cfg(feature = "serde")]
impl core::error::Error for CompactSerError {}

#[cfg(feature = "serde")]
impl serde::ser::Error for CompactSerError {
    fn custom<T: core::fmt::Display>(_msg: T) -> Self {
        Self
    }
}

#[cfg(feature = "serde")]
struct CompactStruct {
    fields: usize,
    fail_at: Option<usize>,
}

#[cfg(feature = "serde")]
impl serde::ser::SerializeStruct for CompactStruct {
    type Ok = usize;
    type Error = CompactSerError;

    fn serialize_field<T: ?Sized + serde::Serialize>(
        &mut self,
        _key: &'static str,
        _value: &T,
    ) -> Result<(), CompactSerError> {
        use serde::ser::Error as _;

        if self.fail_at == Some(self.fields) {
            return Err(CompactSerError::custom("field error"));
        }
        self.fields += 1;
        Ok(())
    }

    fn end(self) -> Result<usize, CompactSerError> {
        Ok(self.fields)
    }
}

#[cfg(feature = "serde")]
struct CompactSerializer {
    fail_at: Option<usize>,
}

#[cfg(feature = "serde")]
impl serde::ser::Serializer for CompactSerializer {
    type Ok = usize;
    type Error = CompactSerError;
    type SerializeSeq = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTuple = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTupleStruct = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeTupleVariant = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeMap = serde::ser::Impossible<usize, CompactSerError>;
    type SerializeStruct = CompactStruct;
    type SerializeStructVariant = serde::ser::Impossible<usize, CompactSerError>;

    fn is_human_readable(&self) -> bool {
        false
    }
    fn serialize_bool(self, _: bool) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i8(self, _: i8) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i16(self, _: i16) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i32(self, _: i32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_i64(self, _: i64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u8(self, _: u8) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u16(self, _: u16) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u32(self, _: u32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_u64(self, _: u64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_f32(self, _: f32) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_f64(self, _: f64) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_char(self, _: char) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_str(self, _: &str) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_bytes(self, _: &[u8]) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_none(self) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_some<T: ?Sized + serde::Serialize>(self, _: &T) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit(self) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: &T,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<usize, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, CompactSerError> {
        Err(CompactSerError)
    }
    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, CompactSerError> {
        if self.fail_at == Some(usize::MAX) {
            return Err(CompactSerError);
        }
        Ok(CompactStruct { fields: 0, fail_at: self.fail_at })
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, CompactSerError> {
        Err(CompactSerError)
    }
}

mod is_safe_unicode_line_bytes {
    use super::super::is_safe_unicode_line_bytes;

    #[test]
    fn accepts_valid_utf8_printable_ascii_and_unicode_across_all_widths() {
        let accepted: &[&[u8]] = &[
            b"",
            b" ",
            b"!",
            b"~",
            b"Compile plan 123",
            // 2-byte boundaries & letters (0xC2..=0xDF)
            &[0xC2, 0xA0], // U+00A0
            &[0xC3, 0x80], // U+00C0 (À)
            &[0xC3, 0x9C], // U+00DC (Ü, b1 == 0x9C with b0 != 0xD8)
            &[0xC3, 0x9F], // U+00DF (ß)
            &[0xC3, 0xA9], // U+00E9 (é)
            &[0xC3, 0xB6], // U+00F6 (ö)
            &[0xC3, 0xBF], // U+00FF (ÿ, continuation upper bound 0xBF)
            &[0xD8, 0x9B], // U+061B (just below ALM)
            &[0xD8, 0x9D], // U+061D (just above ALM)
            &[0xDF, 0xBF], // U+07FF (upper 2-byte bound)
            // 3-byte boundaries & scripts (0xE0..=0xEF)
            &[0xE0, 0xA0, 0x80], // U+0800 (lower 3-byte bound)
            &[0xE1, 0x80, 0x80], // U+1000 (b0 != 0xE0 with b1 < 0xA0)
            &[0xE2, 0x80, 0x8D], // U+200D (just below LRM)
            &[0xE2, 0x80, 0x90], // U+2010 (just above RLM)
            &[0xE2, 0x80, 0xA7], // U+2027 (just below U+2028)
            &[0xE2, 0x80, 0xAF], // U+202F (just above U+202E)
            &[0xE2, 0x81, 0xA5], // U+2065 (just below U+2066)
            &[0xE2, 0x81, 0xAA], // U+206A (just above U+2069)
            &[0xE2, 0x82, 0x8E], // U+208E (b0 == 0xE2, b1 != 0x80, b2 == 0x8E)
            &[0xE2, 0x82, 0xA6], // U+20A6 (b0 == 0xE2, b1 != 0x81, b2 == 0xA6)
            &[0xE3, 0x80, 0x8E], // U+300E (b0 != 0xE2, b1 == 0x80, b2 == 0x8E)
            &[0xE3, 0x81, 0xA6], // U+3066 (b0 != 0xE2, b1 == 0x81, b2 == 0xA6)
            &[0xEC, 0xA0, 0x80], // U+C800 (b0 != 0xED with b1 >= 0xA0)
            &[0xED, 0x9F, 0xBF], // U+D7FF (just below surrogates)
            &[0xEE, 0x80, 0x80], // U+E000 (just above surrogates)
            &[0xEF, 0xBF, 0xBF], // U+FFFF (upper 3-byte bound)
            // 4-byte boundaries & scripts (0xF0..=0xF4)
            &[0xF0, 0x90, 0x80, 0x80], // U+10000 (lower 4-byte bound)
            &[0xF1, 0x80, 0x80, 0x80], // U+40000 (b0 != 0xF0 with b1 < 0x90)
            &[0xF3, 0x90, 0x80, 0x80], // U+D0000 (b0 != 0xF4 with b1 >= 0x90)
            &[0xF4, 0x8F, 0xBF, 0xBF], // U+10FFFF (upper 4-byte bound)
            "Größe prüfen — 日本語 / 한국어 / العربية / עברית / Кириллица 😀".as_bytes(),
        ];
        for bytes in accepted {
            assert!(is_safe_unicode_line_bytes(bytes), "expected acceptance for {bytes:02X?}");
        }
    }

    #[test]
    fn rejects_invalid_utf8_controls_line_separators_and_bidi_controls() {
        let rejected: &[&[u8]] = &[
            // C0 controls and DEL
            &[0x00],
            &[0x09],
            &[0x0A],
            &[0x0D],
            &[0x1B],
            &[0x1F],
            &[0x7F],
            // Multi-byte pairing with C0/DEL to kill relaxed 2-byte lead guards
            &[0x0A, 0x80],
            &[0x7F, 0x80],
            // Lone continuation & invalid leads
            &[0x80],
            &[0xBF],
            &[0xC0, 0xAF],
            &[0xC1, 0xBF],
            &[0xF5, 0x80, 0x80, 0x80],
            &[0xF7, 0xBF, 0xBF, 0xBF],
            &[0xF8],
            &[0xFF],
            // Truncated & bad-continuation 2-byte
            &[0xC2],
            &[b'a', 0xC3],
            &[0xC3, 0x7F],
            &[0xC3, 0xC0],
            // C1 controls (U+0080..=U+009F incl. U+0085) & U+061C
            &[0xC2, 0x80],
            &[0xC2, 0x85],
            &[0xC2, 0x9B],
            &[0xC2, 0x9F],
            &[0xD8, 0x9C],
            // Truncated & bad-continuation 3-byte
            &[0xE0],
            &[0xE0, 0xA0],
            &[b'a', 0xE2, 0x80],
            &[0xE1, 0x7F, 0x80],
            &[0xE1, 0xC0, 0x80],
            &[0xE1, 0x80, 0x7F],
            &[0xE1, 0x80, 0xC0],
            // Overlong 3-byte & UTF-16 surrogates
            &[0xE0, 0x9F, 0xBF],
            &[0xED, 0xA0, 0x80],
            &[0xED, 0xBF, 0xBF],
            // U+200E, U+200F, U+2028..=U+202E, U+2066..=U+2069
            &[0xE2, 0x80, 0x8E],
            &[0xE2, 0x80, 0x8F],
            &[0xE2, 0x80, 0xA8],
            &[0xE2, 0x80, 0xA9],
            &[0xE2, 0x80, 0xAA],
            &[0xE2, 0x80, 0xAB],
            &[0xE2, 0x80, 0xAC],
            &[0xE2, 0x80, 0xAD],
            &[0xE2, 0x80, 0xAE],
            &[0xE2, 0x81, 0xA6],
            &[0xE2, 0x81, 0xA7],
            &[0xE2, 0x81, 0xA8],
            &[0xE2, 0x81, 0xA9],
            // Truncated & bad-continuation 4-byte
            &[0xF0],
            &[0xF0, 0x90],
            &[0xF0, 0x90, 0x80],
            &[b'a', 0xF0, 0x90, 0x80],
            &[0xF0, 0x7F, 0x80, 0x80],
            &[0xF0, 0x90, 0x7F, 0x80],
            &[0xF0, 0x90, 0x80, 0x7F],
            &[0xF0, 0x90, 0x80, 0xC0],
            // Overlong 4-byte & above U+10FFFF
            &[0xF0, 0x8F, 0xBF, 0xBF],
            &[0xF4, 0x90, 0x80, 0x80],
            // Trailing unsafe scalar after valid prefix
            b"ok\n",
            "Größe\u{202E}end".as_bytes(),
        ];
        for bytes in rejected {
            assert!(!is_safe_unicode_line_bytes(bytes), "expected rejection for {bytes:02X?}");
        }
    }
}

mod is_safe_unicode_line {
    use super::super::is_safe_unicode_line;

    #[test]
    fn accepts_multilingual_text_and_rejects_controls_separators_and_bidi() {
        assert!(is_safe_unicode_line(""));
        assert!(is_safe_unicode_line("Größe prüfen — 日本語 / العربية / עברית / 😀"));
        for bad in [
            "\0", "\t", "\n", "\r", "\x1f", "\x7f", "\u{0080}", "\u{0085}", "\u{009f}", "\u{061c}",
            "\u{200e}", "\u{200f}", "\u{2028}", "\u{2029}", "\u{202a}", "\u{202e}", "\u{2066}",
            "\u{2069}",
        ] {
            assert!(!is_safe_unicode_line(bad), "must reject {bad:?}");
        }
    }
}
