use alloc::vec::Vec;

use proptest::prelude::*;
use symbiote_petri::{GuardTag, MAX_PLACES, MAX_TRANSITIONS, PortKind, TransitionBody};
use verin::ClosedSet;

use symbiote_atlas::{
    CombinatorError, JoinerMode, MAX_FAN_OUT_BRANCHES, composite_step, fan_out_join,
    fan_out_join_place_count, guarded_branch, guarded_branch_place_count, sequence,
    sequence_place_count, with_terminal_branch,
};

mod joiner_mode {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..2) {
            let mode = JoinerMode::members()[idx];
            prop_assert_eq!(mode.index(), idx);
            prop_assert_eq!(JoinerMode::verus_from_index(idx), Some(mode));
            prop_assert_eq!(JoinerMode::parse(mode.as_str()), Ok(mode));
            prop_assert_eq!(JoinerMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
        }
    }
}

mod sequence_place_count {
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_capacity_bounds(
            count in prop_oneof![0usize..=32, (MAX_PLACES - 8)..=(MAX_PLACES + 16)]
        ) {
            let expected = (1..MAX_PLACES).contains(&count).then_some(count + 1);
            prop_assert_eq!(sequence_place_count(count), expected);
        }
    }
}

mod sequence {
    use super::*;

    proptest! {
        #[test]
        fn preserves_step_order_and_place_transition_counts(
            len in prop_oneof![
                Just(0usize),
                1usize..=32,
                Just(MAX_PLACES - 1),
                MAX_PLACES..=(MAX_PLACES + 14)
            ]
        ) {
            let steps: Vec<usize> = (0..len).collect();
            let result = sequence(steps);
            if len == 0 {
                prop_assert_eq!(result, Err(CombinatorError::EmptySteps));
            } else if len >= MAX_PLACES {
                prop_assert_eq!(
                    result,
                    Err(CombinatorError::PlaceLimitExceeded {
                        required: len + 1,
                        max: MAX_PLACES,
                    })
                );
            } else {
                let counts = result.map(|wf| {
                    (wf.net().places().len(), wf.net().transitions().len(), wf.terminals().len())
                });
                prop_assert_eq!(counts, Ok((len + 1, len, 0)));
            }
        }
    }
}

mod fan_out_join_place_count {
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_branch_bounds(count in 0usize..=90) {
            let expected = (1..=MAX_FAN_OUT_BRANCHES)
                .contains(&count)
                .then_some(2 * count + 2);
            prop_assert_eq!(fan_out_join_place_count(count), expected);
        }
    }
}

mod fan_out_join {
    use super::*;

    proptest! {
        #[test]
        fn preserves_branch_count_and_dependency_join_order(
            len in prop_oneof![
                Just(0usize),
                1usize..=MAX_FAN_OUT_BRANCHES,
                (MAX_FAN_OUT_BRANCHES + 1)..=80usize
            ]
        ) {
            let branches: Vec<usize> = (1..=len).collect();
            let result = fan_out_join(0usize, branches, usize::MAX);
            if len == 0 {
                prop_assert_eq!(result, Err(CombinatorError::EmptyBranches));
            } else if len > MAX_FAN_OUT_BRANCHES {
                prop_assert_eq!(
                    result,
                    Err(CombinatorError::BranchLimitExceeded {
                        count: len,
                        max: MAX_FAN_OUT_BRANCHES,
                    })
                );
            } else {
                let summary = result.map(|wf| {
                    let join_tr = &wf.net().transitions()[len + 1];
                    let all_dep = join_tr.inputs().iter().all(|p| p.kind() == PortKind::Dependency);
                    let places_strictly_increasing = join_tr
                        .inputs()
                        .windows(2)
                        .all(|w| w[0].place() < w[1].place());
                    (
                        wf.net().places().len(),
                        wf.net().transitions().len(),
                        join_tr.inputs().len(),
                        all_dep,
                        places_strictly_increasing,
                    )
                });
                prop_assert_eq!(summary, Ok((2 * len + 2, len + 2, len, true, true)));
            }
        }
    }
}

mod guarded_branch_place_count {
    use super::*;

    proptest! {
        #[test]
        fn matches_exact_transition_limits(
            count in prop_oneof![0usize..=32, (MAX_TRANSITIONS - 8)..=(MAX_TRANSITIONS + 16)],
            mode_idx in 0usize..2,
        ) {
            let joiner_mode = JoinerMode::members()[mode_idx];
            let (expected_places, max) = match joiner_mode {
                JoinerMode::DirectExit => (3, MAX_TRANSITIONS - 1),
                JoinerMode::MergedJoiner => (4, MAX_TRANSITIONS - 2),
            };
            let expected = (1..=max).contains(&count).then_some(expected_places);
            prop_assert_eq!(guarded_branch_place_count(count, joiner_mode), expected);
        }
    }
}

mod guarded_branch {
    use super::*;

    proptest! {
        #[test]
        fn accepts_distinct_guards_and_rejects_empty_or_overflow(
            len in prop_oneof![
                Just(0usize),
                1usize..=20usize,
                Just(MAX_TRANSITIONS - 3),
                Just(MAX_TRANSITIONS - 2),
                Just(MAX_TRANSITIONS - 1),
                MAX_TRANSITIONS..=(MAX_TRANSITIONS + 4),
            ],
            has_joiner in any::<bool>(),
        ) {
            let branches: Option<Vec<(GuardTag, usize)>> = (1..=len)
                .enumerate()
                .map(|(idx, n)| {
                    u16::try_from(((n - 1) % 1024) + 1)
                        .ok()
                        .and_then(GuardTag::try_from_u16)
                        .map(|tag| (tag, idx))
                })
                .collect();
            prop_assert_eq!(branches.as_ref().map(Vec::len), Some(len));
            let Some(branches) = branches else {
                return Err(proptest::test_runner::TestCaseError::fail("branch tags failed"));
            };
            let joiner = has_joiner.then_some(usize::MAX);
            let result = guarded_branch(0usize, branches, joiner);
            let max = if has_joiner { MAX_TRANSITIONS - 2 } else { MAX_TRANSITIONS - 1 };
            if len == 0 {
                prop_assert_eq!(result, Err(CombinatorError::EmptyBranches));
            } else if len > max {
                prop_assert_eq!(result, Err(CombinatorError::BranchLimitExceeded { count: len, max }));
            } else {
                let expected_places = if has_joiner { 4 } else { 3 };
                let expected_transitions = if has_joiner { len + 2 } else { len + 1 };
                let summary =
                    result.map(|wf| (wf.net().places().len(), wf.net().transitions().len()));
                prop_assert_eq!(summary, Ok((expected_places, expected_transitions)));
            }
        }

        #[test]
        fn rejects_duplicate_guard_tags_with_or_without_joiner(
            raw_tag in 1u16..=1024,
            has_joiner in any::<bool>(),
        ) {
            let Some(tag) = GuardTag::try_from_u16(raw_tag) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid guard tag"));
            };
            let joiner = has_joiner.then_some(usize::MAX);
            let result = guarded_branch(0usize, alloc::vec![(tag, 1usize), (tag, 2usize)], joiner);
            prop_assert_eq!(result, Err(CombinatorError::DuplicateGuard(tag)));
        }
    }
}

mod composite_step {
    use super::*;

    proptest! {
        #[test]
        fn wraps_any_valid_sequence_without_losing_child(len in 1usize..=16usize) {
            let child = sequence((0..len).collect());
            let wrapped = child.and_then(|inner| {
                let expected_body = TransitionBody::Composite(alloc::boxed::Box::new(inner.clone()));
                composite_step(inner).map(|outer| {
                    (
                        outer.net().places().len(),
                        outer.net().transitions().len(),
                        outer.net().transitions()[0].body() == &expected_body,
                    )
                })
            });
            prop_assert_eq!(wrapped, Ok((2, 1, true)));
        }
    }
}

mod with_terminal_branch {
    use super::*;

    proptest! {
        #[test]
        fn always_produces_valid_workflow_with_one_terminal(
            main_id in any::<u32>(),
            side_id in any::<u32>(),
        ) {
            let summary = with_terminal_branch(main_id, side_id).map(|wf| {
                (
                    wf.net().places().len(),
                    wf.net().transitions().len(),
                    wf.terminals().len(),
                    wf.net().transitions()[0].body() == &TransitionBody::Atomic(main_id),
                    wf.net().transitions()[1].body() == &TransitionBody::Atomic(side_id),
                )
            });
            prop_assert_eq!(summary, Ok((4, 2, 1, true, true)));
        }
    }
}
