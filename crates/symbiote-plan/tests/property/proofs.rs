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

        fn expected_counts_ok(places: usize, transitions: usize, fork: usize, join: usize) -> bool {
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
