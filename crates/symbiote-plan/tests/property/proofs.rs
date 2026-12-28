#[cfg(feature = "serde")]
#[expect(
    clippy::duplicate_mod,
    reason = "blackbox_imports forbids cross-module crate::/super:: imports in tests/{unit,property}/"
)]
#[path = "../common/compact_serializer.rs"]
mod compact_serializer;

use alloc::vec;
use alloc::vec::Vec;
use proptest::prelude::*;
use symbiote_petri::PortKind;

use crate::{
    CompiledBudget, CompiledBudgetError, GateRouteDecision, MaxTaskTries, PETRI_MAX_PLACES,
    PETRI_MAX_TRANSITIONS, PLAN_GATE_FAIL_GUARD_RAW, PLAN_GATE_PASS_GUARD_RAW,
    PLAN_WORK_DONE_GUARD_RAW, TaskAttempt, TaskTryNumber, WorkOutcomeDecision,
    classify_dependency_ports, classify_gate_transition_outcome, classify_work_transition_outcome,
    gate_capability_raw, gate_pass_capability_raw, is_safe_unicode_line,
    is_safe_unicode_line_bytes, is_topologically_ordered, task_capability_raw,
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

    #[cfg(feature = "serde")]
    mod serialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Serialize::serialize"
        )]
        mod serialize {
            use crate::{CompiledBudget, MAX_COMPILED_PLAN_TICKS};
            use proptest::prelude::*;

            use super::super::super::compact_serializer::CompactSerializer;

            proptest! {
                #[test]
                fn serializes_compact_and_json_with_bounded_ticks(
                    tasks in 1usize..=8,
                ) {
                    let (places, transitions, fork, join) = if tasks == 1 {
                        (2usize, 1usize, 0usize, 0usize)
                    } else {
                        (2 + 2 * tasks, tasks + 2, 1usize, 1usize)
                    };
                    let budget = CompiledBudget::try_new(places, transitions, fork, join);
                    prop_assert!(budget.is_ok());
                    if let Ok(budget) = budget {
                        let b_c = serde::Serialize::serialize(
                            &budget,
                            CompactSerializer { fail_at: None },
                        )
                        .ok();
                        prop_assert_eq!(b_c, Some(4));
                        for fail in [0, 1, 2, 3, 999, usize::MAX] {
                            let err = serde::Serialize::serialize(
                                &budget,
                                CompactSerializer { fail_at: Some(fail) },
                            );
                            prop_assert!(err.is_err());
                        }
                        let ticks = budget.worst_case_clean_ticks();
                        prop_assert!(ticks <= MAX_COMPILED_PLAN_TICKS);
                    }
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use crate::CompiledBudget;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn round_trips_valid_and_rejects_invalid_json(
                    tasks in 1usize..=8,
                ) {
                    let (places, transitions, fork, join) = if tasks == 1 {
                        (2usize, 1usize, 0usize, 0usize)
                    } else {
                        (2 + 2 * tasks, tasks + 2, 1usize, 1usize)
                    };
                    let budget = CompiledBudget::try_new(places, transitions, fork, join);
                    prop_assert!(budget.is_ok());
                    if let Ok(budget) = budget {
                        let b_enc = serde_json::to_string(&budget);
                        prop_assert!(b_enc.is_ok());
                        if let Ok(b_json) = b_enc {
                            let b_dec = serde_json::from_str::<CompiledBudget>(&b_json).ok();
                            prop_assert_eq!(b_dec, Some(budget));
                        }
                    }
                    let bad_budget = "{\"places\":2,\"transitions\":1,\"fork_transitions\":1,\"join_transitions\":0}";
                    prop_assert!(serde_json::from_str::<CompiledBudget>(bad_budget).is_err());
                }
            }
        }
    }
}

mod task_capability_raw {
    use super::*;

    proptest! {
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

mod gate_capability_raw {
    use super::*;

    proptest! {
        #[test]
        fn maps_within_petri_transition_bound_and_rejects_overflow(idx in 0usize..=1025) {
            prop_assert_eq!(gate_capability_raw(idx).is_some(), idx < PETRI_MAX_TRANSITIONS);
            prop_assert_eq!(gate_capability_raw(PETRI_MAX_TRANSITIONS), None);
        }
    }
}

mod gate_pass_capability_raw {
    use super::*;

    proptest! {
        #[test]
        fn maps_within_petri_transition_bound_and_rejects_overflow(idx in 0usize..=1025) {
            prop_assert_eq!(gate_pass_capability_raw(idx).is_some(), idx < PETRI_MAX_TRANSITIONS);
            prop_assert_eq!(gate_pass_capability_raw(PETRI_MAX_TRANSITIONS), None);
        }
    }
}

mod classify_work_transition_outcome {
    use super::*;

    proptest! {
        #[test]
        fn routes_work_done_to_gate_and_halts_other_tags(tag_raw in 1u16..=4) {
            let Some(tag) = symbiote_petri::GuardTag::try_from_u16(tag_raw) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid guard tag"));
            };
            let expected_work = if tag_raw == PLAN_WORK_DONE_GUARD_RAW {
                WorkOutcomeDecision::RouteToGate
            } else {
                WorkOutcomeDecision::HaltWithoutGate
            };
            prop_assert_eq!(classify_work_transition_outcome(tag), expected_work);
        }
    }
}

mod classify_gate_transition_outcome {
    use super::*;

    proptest! {
        #[test]
        fn routes_pass_retry_and_exhausted_decisions_by_attempt_and_guard(tag_raw in 1u16..=4) {
            let Some(tag) = symbiote_petri::GuardTag::try_from_u16(tag_raw) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid guard tag"));
            };
            let Ok(att) = TaskAttempt::try_new(TaskTryNumber::FIRST, MaxTaskTries::DEFAULT) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid default attempt"));
            };
            let Ok(final_att) = TaskAttempt::try_new(TaskTryNumber::FIRST, MaxTaskTries::ONE) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid final attempt"));
            };
            let expected_gate = if tag_raw == PLAN_GATE_PASS_GUARD_RAW {
                GateRouteDecision::AdvanceToTaskExit
            } else if tag_raw == PLAN_GATE_FAIL_GUARD_RAW {
                GateRouteDecision::RetryNextAttempt(TaskTryNumber::const_new::<2>())
            } else {
                GateRouteDecision::HaltUnmatched
            };
            prop_assert_eq!(classify_gate_transition_outcome(att, tag), expected_gate);
            let expected_final_gate = if tag_raw == PLAN_GATE_PASS_GUARD_RAW {
                GateRouteDecision::AdvanceToTaskExit
            } else if tag_raw == PLAN_GATE_FAIL_GUARD_RAW {
                GateRouteDecision::HaltExhausted
            } else {
                GateRouteDecision::HaltUnmatched
            };
            prop_assert_eq!(classify_gate_transition_outcome(final_att, tag), expected_final_gate);
        }
    }
}

mod is_topologically_ordered {
    use super::*;

    proptest! {
        #[test]
        fn rejects_out_of_bounds_and_reversed_dependency_edges(extra in 0usize..=8) {
            let out_of_range = 2 + extra;
            prop_assert!(!is_topologically_ordered(&[0, 1], &[(out_of_range, 1)]));
            prop_assert!(!is_topologically_ordered(&[0, 1], &[(0, out_of_range)]));
            prop_assert!(!is_topologically_ordered(&[1, 0, 2], &[(0, 1), (1, 2)]));
            prop_assert!(is_topologically_ordered(&[0, 1, 2], &[(0, 1), (1, 2)]));
        }
    }
}

mod test_support {
    pub(super) fn oracle_is_safe_unicode_scalar(ch: char) -> bool {
        !ch.is_control()
            && !matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    }

    pub(super) fn oracle_is_safe_unicode_line_bytes(bytes: &[u8]) -> bool {
        core::str::from_utf8(bytes).is_ok_and(|s| s.chars().all(oracle_is_safe_unicode_scalar))
    }
}

use test_support::{oracle_is_safe_unicode_line_bytes, oracle_is_safe_unicode_scalar};

mod is_safe_unicode_line_bytes {
    use super::*;

    proptest! {
        #[test]
        fn matches_utf8_and_scalar_oracle_on_arbitrary_bytes_and_boundaries(
            raw in prop::collection::vec(any::<u8>(), 0..=16),
            unicode in any::<alloc::string::String>(),
            boundary_idx in 0usize..64,
        ) {
            prop_assert_eq!(
                is_safe_unicode_line_bytes(&raw),
                oracle_is_safe_unicode_line_bytes(&raw)
            );
            prop_assert_eq!(
                is_safe_unicode_line_bytes(unicode.as_bytes()),
                oracle_is_safe_unicode_line_bytes(unicode.as_bytes())
            );
            let boundaries: &[&[u8]] = &[
                b"",
                b" ",
                b"~",
                &[0x00],
                &[0x1F],
                &[0x7F],
                &[0x0A, 0x80],
                &[0x7F, 0x80],
                &[0x80],
                &[0xC0, 0xAF],
                &[0xC1, 0xBF],
                &[0xC2],
                &[b'a', 0xC3],
                &[0xC3, 0x7F],
                &[0xC3, 0xC0],
                &[0xC2, 0x80],
                &[0xC2, 0x85],
                &[0xC2, 0x9F],
                &[0xC2, 0xA0],
                &[0xC3, 0x80],
                &[0xC3, 0x9C],
                &[0xC3, 0xBF],
                &[0xD8, 0x9B],
                &[0xD8, 0x9C],
                &[0xD8, 0x9D],
                &[0xDF, 0xBF],
                &[0xE0],
                &[0xE0, 0xA0],
                &[b'a', 0xE2, 0x80],
                &[0xE1, 0x7F, 0x80],
                &[0xE1, 0xC0, 0x80],
                &[0xE1, 0x80, 0x7F],
                &[0xE1, 0x80, 0xC0],
                &[0xE0, 0x9F, 0xBF],
                &[0xE0, 0xA0, 0x80],
                &[0xE1, 0x80, 0x80],
                &[0xE2, 0x80, 0x8D],
                &[0xE2, 0x80, 0x8E],
                &[0xE2, 0x80, 0x8F],
                &[0xE2, 0x80, 0x90],
                &[0xE2, 0x80, 0xA7],
                &[0xE2, 0x80, 0xA8],
                &[0xE2, 0x80, 0xAE],
                &[0xE2, 0x80, 0xAF],
                &[0xE2, 0x81, 0xA5],
                &[0xE2, 0x81, 0xA6],
                &[0xE2, 0x81, 0xA9],
                &[0xE2, 0x81, 0xAA],
                &[0xE2, 0x82, 0x8E],
                &[0xE2, 0x82, 0xA6],
                &[0xE3, 0x80, 0x8E],
                &[0xE3, 0x81, 0xA6],
                &[0xEC, 0xA0, 0x80],
                &[0xED, 0x9F, 0xBF],
                &[0xED, 0xA0, 0x80],
                &[0xED, 0xBF, 0xBF],
                &[0xEE, 0x80, 0x80],
                &[0xEF, 0xBF, 0xBF],
                &[0xF0],
                &[0xF0, 0x90],
                &[0xF0, 0x90, 0x80],
                &[b'a', 0xF0, 0x90, 0x80],
                &[0xF0, 0x7F, 0x80, 0x80],
                &[0xF0, 0x90, 0x7F, 0x80],
                &[0xF0, 0x90, 0x80, 0x7F],
                &[0xF0, 0x90, 0x80, 0xC0],
                &[0xF0, 0x8F, 0xBF, 0xBF],
                &[0xF0, 0x90, 0x80, 0x80],
                &[0xF1, 0x80, 0x80, 0x80],
                &[0xF3, 0x90, 0x80, 0x80],
                &[0xF4, 0x8F, 0xBF, 0xBF],
                &[0xF4, 0x90, 0x80, 0x80],
                &[0xF5, 0x80, 0x80, 0x80],
                &[0xF8],
            ];
            for sample in boundaries {
                prop_assert_eq!(
                    is_safe_unicode_line_bytes(sample),
                    oracle_is_safe_unicode_line_bytes(sample)
                );
            }
            let pick = boundaries[boundary_idx % boundaries.len()];
            prop_assert_eq!(
                is_safe_unicode_line_bytes(pick),
                oracle_is_safe_unicode_line_bytes(pick)
            );
        }
    }
}

mod is_safe_unicode_line {
    use super::*;

    proptest! {
        #[test]
        fn matches_char_oracle_on_arbitrary_strings_and_all_unsafe_classes(
            s in any::<alloc::string::String>(),
            ch in any::<char>(),
        ) {
            prop_assert_eq!(is_safe_unicode_line(&s), s.chars().all(oracle_is_safe_unicode_scalar));
            let single = alloc::format!("{ch}");
            prop_assert_eq!(is_safe_unicode_line(&single), oracle_is_safe_unicode_scalar(ch));
            for forbidden in [
                '\0', '\t', '\n', '\r', '\x1f', '\x7f', '\u{0080}', '\u{0085}', '\u{009f}',
                '\u{061c}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}', '\u{202a}', '\u{202e}',
                '\u{2066}', '\u{2069}',
            ] {
                let bad = alloc::format!("a{forbidden}b");
                prop_assert!(!is_safe_unicode_line(&bad));
            }
            prop_assert!(is_safe_unicode_line("Größe prüfen — 日本語 😀"));
        }
    }
}

mod gate_loop_net_size_limits {
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn rejects_root_leaf_and_dense_transition_overflows(
            extra_roots in 1usize..=8,
            extra_leaves in 1usize..=8,
            dense_edges in 850usize..=950,
        ) {
            prop_assert!(
                crate::net_size::GateLoopNetSize::try_new(
                    10,
                    0,
                    64 + extra_roots,
                    1,
                    crate::domain::MaxTaskTries::ONE,
                )
                .is_err()
            );
            prop_assert!(
                crate::net_size::GateLoopNetSize::try_new(
                    10,
                    0,
                    1,
                    64 + extra_leaves,
                    crate::domain::MaxTaskTries::ONE,
                )
                .is_err()
            );
            prop_assert!(
                crate::net_size::GateLoopNetSize::try_new(
                    100,
                    dense_edges,
                    1,
                    1,
                    crate::domain::MaxTaskTries::ONE,
                )
                .is_err()
            );
        }
    }
}
