use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use core::str::FromStr;

use symbiote_petri::{
    ColoredToken, GuardTag, MAX_PLACES, MAX_TRANSITIONS, PetriNetError, PlaceId, PortKind,
    TransitionBody, TransitionError, TransitionId, WorkflowNetError,
};
use verin::ClosedSet;

use symbiote_atlas::{
    CombinatorError, JoinerMode, MAX_FAN_OUT_BRANCHES, composite_step, fan_out_join,
    fan_out_join_place_count, guarded_branch, guarded_branch_place_count, sequence,
    sequence_place_count, with_terminal_branch,
};

mod joiner_mode {
    use super::*;

    #[test]
    fn enforces_closed_set_wire_values_and_index_round_trips() {
        assert_eq!(JoinerMode::members(), &[JoinerMode::DirectExit, JoinerMode::MergedJoiner]);
        for (idx, &mode) in JoinerMode::members().iter().enumerate() {
            assert_eq!(mode.index(), idx);
            assert_eq!(*mode.refined_index().as_inner(), idx);
            assert_eq!(JoinerMode::verus_from_index(idx), Some(mode));
            assert_eq!(JoinerMode::parse(mode.as_str()), Ok(mode));
            assert_eq!(JoinerMode::from_str(mode.as_str()), Ok(mode));
            assert_eq!(JoinerMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
            assert_eq!(mode.to_string(), mode.as_str());
        }
        assert_eq!(JoinerMode::verus_from_index(2), None);
        assert_eq!(JoinerMode::verus_parse_bytes(b"other"), None);
        assert!(JoinerMode::parse("other").is_err());
        assert!(JoinerMode::from_str("other").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &mode in JoinerMode::members() {
            let encoded = serde_json::to_string(&mode);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<JoinerMode>(&json).ok(), Some(mode));
            }
        }
        assert!(serde_json::from_str::<JoinerMode>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<JoinerMode>("123").is_err());
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        assert!(schemars::schema_for!(JoinerMode).as_object().is_some());
    }
}

mod combinator_error {
    use super::*;

    #[test]
    fn formats_every_variant_clearly() {
        let p1 = PlaceId::const_new::<1>();
        let g1 = GuardTag::const_new::<3>();
        assert!(CombinatorError::EmptySteps.to_string().contains("at least one"));
        assert!(CombinatorError::EmptyBranches.to_string().contains("at least one branch"));
        assert!(
            CombinatorError::PlaceLimitExceeded { required: MAX_PLACES + 1, max: MAX_PLACES }
                .to_string()
                .contains("1025")
        );
        assert!(
            CombinatorError::BranchLimitExceeded { count: 65, max: MAX_FAN_OUT_BRANCHES }
                .to_string()
                .contains("65")
        );
        assert!(CombinatorError::DuplicateGuard(g1).to_string().contains('3'));
        assert!(
            CombinatorError::Transition(TransitionError::EmptyInputs)
                .to_string()
                .contains("transition validation failed")
        );
        assert!(
            CombinatorError::PetriNet(PetriNetError::EmptyPlaces)
                .to_string()
                .contains("petri net validation failed")
        );
        assert!(
            CombinatorError::WorkflowNet(WorkflowNetError::SameEntryAndExit(p1))
                .to_string()
                .contains("workflow net validation failed")
        );
    }
}

mod sequence_place_count {
    use super::*;

    #[test]
    fn accepts_valid_counts_and_rejects_zero_or_overflow() {
        assert_eq!(sequence_place_count(0), None);
        assert_eq!(sequence_place_count(1), Some(2));
        assert_eq!(sequence_place_count(MAX_PLACES - 1), Some(MAX_PLACES));
        assert_eq!(sequence_place_count(MAX_PLACES), None);
        assert_eq!(sequence_place_count(usize::MAX), None);
    }
}

mod sequence {
    use super::*;

    #[test]
    fn builds_linear_chain_and_fires_from_entry_to_exit() {
        let checked = sequence(vec!["plan", "code", "verify"]).map(|wf| {
            assert_eq!(wf.entry(), PlaceId::const_new::<1>());
            assert_eq!(wf.exit(), PlaceId::const_new::<4>());
            assert_eq!(wf.terminals(), []);
            assert_eq!(wf.net().places().len(), 4);
            assert_eq!(wf.net().transitions().len(), 3);

            for (idx, tr) in wf.net().transitions().iter().enumerate() {
                assert_eq!(tr.inputs().len(), 1);
                assert_eq!(tr.inputs()[0].kind(), PortKind::Dependency);
                assert_eq!(tr.inputs()[0].guard(), None);
                assert_eq!(tr.outputs().len(), 1);
                assert_eq!(tr.body(), &TransitionBody::Atomic(["plan", "code", "verify"][idx]));
            }

            let tok = ColoredToken::new(1u64, 10u64, GuardTag::const_new::<1>());
            let m0 = wf.initial_marking(tok);
            let o1 = wf.fire(&m0, TransitionId::const_new::<1>(), &[0], &tok);
            let o2 =
                o1.and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &tok));
            let o3 =
                o2.and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &tok));
            assert_eq!(o3.map(|r| r.marking().count_at(wf.exit())), Ok(1));
        });
        assert_eq!(checked, Ok(()));
    }

    #[test]
    fn accepts_maximum_capacity_and_rejects_empty_or_oversized() {
        assert_eq!(sequence::<&str>(Vec::new()), Err(CombinatorError::EmptySteps));
        assert_eq!(sequence::<usize>(Vec::new()), Err(CombinatorError::EmptySteps));

        let max_steps: Vec<usize> = (0..(MAX_PLACES - 1)).collect();
        let max_wf = sequence(max_steps);
        assert_eq!(max_wf.as_ref().map(|wf| wf.net().places().len()), Ok(MAX_PLACES));
        assert_eq!(max_wf.as_ref().map(|wf| wf.net().transitions().len()), Ok(MAX_PLACES - 1));

        let too_many: Vec<usize> = (0..MAX_PLACES).collect();
        assert_eq!(
            sequence(too_many),
            Err(CombinatorError::PlaceLimitExceeded { required: MAX_PLACES + 1, max: MAX_PLACES })
        );
    }
}

mod fan_out_join_place_count {
    use super::*;

    #[test]
    fn accepts_valid_branch_counts_and_rejects_zero_or_overflow() {
        assert_eq!(fan_out_join_place_count(0), None);
        assert_eq!(fan_out_join_place_count(1), Some(4));
        assert_eq!(fan_out_join_place_count(3), Some(8));
        assert_eq!(
            fan_out_join_place_count(MAX_FAN_OUT_BRANCHES),
            Some(2 * MAX_FAN_OUT_BRANCHES + 2)
        );
        assert_eq!(fan_out_join_place_count(MAX_FAN_OUT_BRANCHES + 1), None);
        assert_eq!(fan_out_join_place_count(usize::MAX), None);
    }
}

mod fan_out_join {
    use super::*;

    #[test]
    fn forks_and_rejoins_in_declared_branch_order() {
        let checked = fan_out_join("split", vec!["left", "middle", "right"], "merge").map(|wf| {
            assert_eq!(wf.net().places().len(), 8);
            assert_eq!(wf.net().transitions().len(), 5);
            assert_eq!(wf.entry(), PlaceId::const_new::<1>());
            assert_eq!(wf.exit(), PlaceId::const_new::<8>());
            assert_eq!(wf.terminals(), []);

            let join_checked = wf.net().transition(TransitionId::const_new::<5>()).map(|join_tr| {
                let input_places: Vec<PlaceId> =
                    join_tr.inputs().iter().map(symbiote_petri::InputPort::place).collect();
                assert_eq!(
                    input_places,
                    vec![
                        PlaceId::const_new::<3>(),
                        PlaceId::const_new::<5>(),
                        PlaceId::const_new::<7>(),
                    ]
                );
                assert!(join_tr.inputs().iter().all(|port| port.kind() == PortKind::Dependency));
            });
            assert_eq!(join_checked, Some(()));

            // Fire starter, then fire branches in reverse order, then join.
            // Joiner consumed tokens must still follow declared branch order [left, middle, right].
            let g = GuardTag::const_new::<1>();
            let start_tok = ColoredToken::new(1u64, 1u64, g);
            let left_tok = ColoredToken::new(2u64, 10u64, g);
            let mid_tok = ColoredToken::new(3u64, 20u64, g);
            let right_tok = ColoredToken::new(4u64, 30u64, g);
            let joined_tok = ColoredToken::new(5u64, 40u64, g);

            let m0 = wf.initial_marking(start_tok);
            let fired = wf
                .fire(&m0, TransitionId::const_new::<1>(), &[0], &start_tok)
                .and_then(|r| {
                    wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &right_tok)
                })
                .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &mid_tok))
                .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &left_tok))
                .and_then(|r| {
                    wf.fire(r.marking(), TransitionId::const_new::<5>(), &[0, 0, 0], &joined_tok)
                });
            assert_eq!(
                fired.map(|r| (r.consumed().to_vec(), r.marking().count_at(wf.exit()))),
                Ok((vec![left_tok, mid_tok, right_tok], 1))
            );
        });
        assert_eq!(checked, Ok(()));
    }

    #[test]
    fn accepts_maximum_branches_and_rejects_empty_or_oversized() {
        assert_eq!(
            fan_out_join("start", Vec::<&str>::new(), "join"),
            Err(CombinatorError::EmptyBranches)
        );
        assert_eq!(
            fan_out_join(0usize, Vec::<usize>::new(), 999usize),
            Err(CombinatorError::EmptyBranches)
        );

        let max_branches: Vec<usize> = (0..MAX_FAN_OUT_BRANCHES).collect();
        let max_wf = fan_out_join(0usize, max_branches, 999usize);
        assert_eq!(
            max_wf.as_ref().map(|wf| (wf.net().places().len(), wf.net().transitions().len())),
            Ok((2 * MAX_FAN_OUT_BRANCHES + 2, MAX_FAN_OUT_BRANCHES + 2))
        );

        let too_many: Vec<usize> = (0..=MAX_FAN_OUT_BRANCHES).collect();
        assert_eq!(
            fan_out_join(0usize, too_many, 999usize),
            Err(CombinatorError::BranchLimitExceeded {
                count: MAX_FAN_OUT_BRANCHES + 1,
                max: MAX_FAN_OUT_BRANCHES,
            })
        );
    }
}

mod guarded_branch_place_count {
    use super::*;

    #[test]
    fn computes_places_with_and_without_joiner() {
        assert_eq!(guarded_branch_place_count(0, JoinerMode::DirectExit), None);
        assert_eq!(guarded_branch_place_count(0, JoinerMode::MergedJoiner), None);
        assert_eq!(guarded_branch_place_count(2, JoinerMode::DirectExit), Some(3));
        assert_eq!(guarded_branch_place_count(2, JoinerMode::MergedJoiner), Some(4));
        assert_eq!(
            guarded_branch_place_count(MAX_TRANSITIONS - 1, JoinerMode::DirectExit),
            Some(3)
        );
        assert_eq!(guarded_branch_place_count(MAX_TRANSITIONS, JoinerMode::DirectExit), None);
        assert_eq!(
            guarded_branch_place_count(MAX_TRANSITIONS - 2, JoinerMode::MergedJoiner),
            Some(4)
        );
        assert_eq!(guarded_branch_place_count(MAX_TRANSITIONS - 1, JoinerMode::MergedJoiner), None);
    }
}

mod guarded_branch {
    use super::*;

    #[test]
    fn routes_directly_to_exit_when_joiner_is_none() {
        let g_ok = GuardTag::const_new::<1>();
        let g_retry = GuardTag::const_new::<2>();
        let checked = guarded_branch("classify", vec![(g_ok, "finish"), (g_retry, "rework")], None)
            .map(|wf| {
                assert_eq!(wf.net().places().len(), 3);
                assert_eq!(wf.net().transitions().len(), 3);
                assert_eq!(wf.entry(), PlaceId::const_new::<1>());
                assert_eq!(wf.exit(), PlaceId::const_new::<3>());
                assert_eq!(wf.terminals(), []);

                let entry_tok = ColoredToken::new(1u64, 1u64, g_ok);
                let decision_tok = ColoredToken::new(2u64, 2u64, g_retry);
                let done_tok = ColoredToken::new(3u64, 3u64, g_retry);

                let m0 = wf.initial_marking(entry_tok);
                let routed = wf.fire(&m0, TransitionId::const_new::<1>(), &[0], &decision_tok);
                let after_route = routed.map(|r| {
                    assert!(!wf.is_enabled(r.marking(), TransitionId::const_new::<2>(), &[0]));
                    assert!(wf.is_enabled(r.marking(), TransitionId::const_new::<3>(), &[0]));
                    wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &done_tok)
                        .map(|fin| fin.marking().count_at(wf.exit()))
                });
                assert_eq!(after_route, Ok(Ok(1)));
            });
        assert_eq!(checked, Ok(()));
    }

    #[test]
    fn routes_through_merge_and_joiner_when_joiner_is_some() {
        let g_a = GuardTag::const_new::<10>();
        let g_b = GuardTag::const_new::<20>();
        let checked =
            guarded_branch("route", vec![(g_a, "branch_a"), (g_b, "branch_b")], Some("summarize"))
                .map(|wf| {
                    assert_eq!(wf.net().places().len(), 4);
                    assert_eq!(wf.net().transitions().len(), 4);
                    assert_eq!(wf.entry(), PlaceId::const_new::<1>());
                    assert_eq!(wf.exit(), PlaceId::const_new::<4>());

                    let tok_a = ColoredToken::new(1u64, 10u64, g_a);
                    let m0 = wf.initial_marking(tok_a);
                    let res = wf
                        .fire(&m0, TransitionId::const_new::<1>(), &[0], &tok_a)
                        .and_then(|r| {
                            wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &tok_a)
                        })
                        .and_then(|r| {
                            wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &tok_a)
                        });
                    assert_eq!(res.map(|r| r.marking().count_at(wf.exit())), Ok(1));
                });
        assert_eq!(checked, Ok(()));
    }

    #[test]
    fn rejects_empty_duplicate_guard_and_oversized_branches() {
        let g1 = GuardTag::const_new::<1>();
        assert_eq!(
            guarded_branch("router", Vec::<(GuardTag, &str)>::new(), None),
            Err(CombinatorError::EmptyBranches)
        );
        assert_eq!(
            guarded_branch(0usize, Vec::<(GuardTag, usize)>::new(), None),
            Err(CombinatorError::EmptyBranches)
        );
        assert_eq!(
            guarded_branch("router", vec![(g1, "a"), (g1, "b")], None),
            Err(CombinatorError::DuplicateGuard(g1))
        );
        assert_eq!(
            guarded_branch(0usize, vec![(g1, 1usize), (g1, 2usize)], None),
            Err(CombinatorError::DuplicateGuard(g1))
        );

        let too_many_no_join: Option<Vec<(GuardTag, usize)>> = (1..=MAX_TRANSITIONS)
            .enumerate()
            .map(|(idx, n)| {
                u16::try_from(n).ok().and_then(GuardTag::try_from_u16).map(|tag| (tag, idx))
            })
            .collect();
        assert_eq!(
            too_many_no_join.map(|branches| guarded_branch(0usize, branches, None)),
            Some(Err(CombinatorError::BranchLimitExceeded {
                count: MAX_TRANSITIONS,
                max: MAX_TRANSITIONS - 1,
            }))
        );

        let too_many_with_join: Option<Vec<(GuardTag, usize)>> = (1..MAX_TRANSITIONS)
            .enumerate()
            .map(|(idx, n)| {
                u16::try_from(n).ok().and_then(GuardTag::try_from_u16).map(|tag| (tag, idx))
            })
            .collect();
        assert_eq!(
            too_many_with_join.map(|branches| guarded_branch(0usize, branches, Some(999usize))),
            Some(Err(CombinatorError::BranchLimitExceeded {
                count: MAX_TRANSITIONS - 1,
                max: MAX_TRANSITIONS - 2,
            }))
        );
    }

    #[test]
    fn accepts_max_minus_three_and_max_minus_two_branches_with_joiner_and_rejects_overflow() {
        let make_branches = |count: usize| -> Option<Vec<(GuardTag, usize)>> {
            (1..=count)
                .enumerate()
                .map(|(idx, n)| {
                    u16::try_from(n).ok().and_then(GuardTag::try_from_u16).map(|tag| (tag, idx))
                })
                .collect()
        };

        let wf_near_max = make_branches(MAX_TRANSITIONS - 3)
            .map(|branches| guarded_branch(0usize, branches, Some(999usize)));
        assert_eq!(
            wf_near_max
                .map(|res| res.map(|wf| (wf.net().places().len(), wf.net().transitions().len()))),
            Some(Ok((4, MAX_TRANSITIONS - 1)))
        );

        let wf_at_max = make_branches(MAX_TRANSITIONS - 2)
            .map(|branches| guarded_branch(0usize, branches, Some(999usize)));
        assert_eq!(
            wf_at_max.as_ref().map(|res| res.as_ref().map(|wf| (
                wf.net().places().len(),
                wf.net().transitions().len(),
                wf.net().transitions().last().map(|t| t.id().as_u16()),
            ))),
            Some(Ok((4, MAX_TRANSITIONS, u16::try_from(MAX_TRANSITIONS).ok())))
        );

        assert_eq!(
            make_branches(MAX_TRANSITIONS - 1).map(|branches| guarded_branch(
                0usize,
                branches,
                Some(999usize)
            )),
            Some(Err(CombinatorError::BranchLimitExceeded {
                count: MAX_TRANSITIONS - 1,
                max: MAX_TRANSITIONS - 2,
            }))
        );

        let wf_direct_max = make_branches(MAX_TRANSITIONS - 1)
            .map(|branches| guarded_branch(0usize, branches, None));
        assert_eq!(
            wf_direct_max
                .map(|res| res.map(|wf| (wf.net().places().len(), wf.net().transitions().len()))),
            Some(Ok((3, MAX_TRANSITIONS)))
        );
    }
}

mod composite_step {
    use super::*;

    #[test]
    fn wraps_child_workflow_in_composite_transition() {
        let checked = sequence(vec!["inner_a", "inner_b"]).and_then(|child| {
            composite_step(child.clone()).map(|outer| {
                assert_eq!(outer.entry(), PlaceId::const_new::<1>());
                assert_eq!(outer.exit(), PlaceId::const_new::<2>());
                assert_eq!(outer.terminals(), []);
                assert_eq!(outer.net().places().len(), 2);
                assert_eq!(outer.net().transitions().len(), 1);
                let tr = &outer.net().transitions()[0];
                assert!(tr.is_composite());
                assert_eq!(tr.inputs().len(), 1);
                assert_eq!(tr.inputs()[0].kind(), PortKind::Dependency);
                assert_eq!(tr.outputs(), &[PlaceId::const_new::<2>()]);
                assert_eq!(tr.body(), &TransitionBody::Composite(alloc::boxed::Box::new(child)));
            })
        });
        assert_eq!(checked, Ok(()));
    }
}

mod with_terminal_branch {
    use super::*;

    #[test]
    fn forks_non_returning_terminal_branch_alongside_main_exit() {
        let checked = with_terminal_branch("deliver", "audit_log").map(|wf| {
            assert_eq!(wf.entry(), PlaceId::const_new::<1>());
            assert_eq!(wf.exit(), PlaceId::const_new::<3>());
            assert_eq!(wf.terminals(), &[PlaceId::const_new::<4>()]);
            assert!(wf.is_terminal(PlaceId::const_new::<4>()));
            assert_eq!(wf.net().places().len(), 4);
            assert_eq!(wf.net().transitions().len(), 2);

            let g = GuardTag::const_new::<1>();
            let tok = ColoredToken::new(1u64, 10u64, g);
            let side_tok = ColoredToken::new(2u64, 20u64, g);

            // Firing main_step delivers to exit immediately without waiting on side_step.
            let after_main =
                wf.fire(&wf.initial_marking(tok), TransitionId::const_new::<1>(), &[0], &tok);
            let after_both = after_main.and_then(|r| {
                assert_eq!(r.marking().count_at(wf.exit()), 1);
                assert_eq!(r.marking().count_at(PlaceId::const_new::<4>()), 0);
                wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &side_tok)
            });
            assert_eq!(
                after_both.map(|r| (
                    r.marking().count_at(wf.exit()),
                    r.marking().count_at(PlaceId::const_new::<4>())
                )),
                Ok((1, 1))
            );
        });
        assert_eq!(checked, Ok(()));
    }
}
