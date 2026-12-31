#[cfg(feature = "serde")]
#[expect(
    clippy::duplicate_mod,
    reason = "blackbox_imports forbids cross-module crate::/super:: imports in tests/{unit,property}/"
)]
#[path = "../common/compact_serializer.rs"]
mod compact_serializer;

use alloc::vec;
use symbiote_petri::PortKind;

use symbiote_plan::{
    CompiledBudget, CompiledBudgetError, PETRI_MAX_TRANSITIONS, PLAN_FIRST_TASK_CAP,
    classify_dependency_ports, is_topologically_ordered, task_capability_raw,
};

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
        use symbiote_plan::MAX_COMPILED_PLAN_TICKS;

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
    }

    #[cfg(feature = "serde")]
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use super::super::super::compact_serializer::CompactSerializer;
            use symbiote_plan::CompiledBudget;

            #[test]
            fn serializes_as_compact_struct_and_propagates_errors() {
                if let Ok(budget) = CompiledBudget::try_new(2, 1, 0, 0) {
                    assert_eq!(
                        serde::Serialize::serialize(&budget, CompactSerializer { fail_at: None })
                            .ok(),
                        Some(4)
                    );
                    for fail in [0, 3, 999, usize::MAX] {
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

    use symbiote_plan::{
        GATE_FAIL_GUARD, GATE_PASS_GUARD, GateRouteDecision, MaxTaskTries, PLAN_FIRST_GATE_CAP,
        PLAN_FIRST_GATE_PASS_CAP, PLAN_LAST_GATE_CAP, PLAN_LAST_GATE_PASS_CAP, TaskAttempt,
        TaskTryNumber, WORK_DONE_GUARD, WorkOutcomeDecision, classify_gate_transition_outcome,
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

mod is_topologically_ordered {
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

    #[test]
    fn rejects_topological_range_and_order_edge_cases() {
        // is_topologically_ordered out-of-range indices and left-half failure
        assert!(!is_topologically_ordered(&[0, 1], &[(2, 1)]));
        assert!(!is_topologically_ordered(&[0, 1], &[(0, 2)]));
        assert!(!is_topologically_ordered(&[1, 0, 2], &[(0, 1), (1, 2)]));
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
