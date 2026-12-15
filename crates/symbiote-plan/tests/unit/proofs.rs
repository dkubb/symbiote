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
