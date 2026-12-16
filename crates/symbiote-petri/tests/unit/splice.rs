use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use super::{PlaceMap, SpliceError, SpliceReservation, rewrite_child_outputs};
use crate::id::{ExitOutputFanout, GuardTag, PlaceId, TransitionId};
use crate::net::{MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet, Transition};
use crate::port::InputPort;
use crate::workflow::WorkflowNet;

pub(super) fn p(raw: u16) -> Option<PlaceId> {
    PlaceId::try_new(raw).ok()
}

pub(super) fn t(raw: u16) -> Option<TransitionId> {
    TransitionId::try_new(raw).ok()
}

pub(super) fn g(raw: u16) -> Option<GuardTag> {
    GuardTag::try_new(raw).ok()
}

pub(super) fn simple_wf(
    p_in: u16,
    p_out: u16,
    tr_id: u16,
    action: u8,
) -> Option<WorkflowNet<u8, GuardTag>> {
    let p1 = p(p_in)?;
    let p2 = p(p_out)?;
    let tr =
        Transition::try_atomic(t(tr_id)?, vec![InputPort::dependency(p1, None)], vec![p2], action)
            .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

pub(super) fn terminal_parent_wf() -> Option<WorkflowNet<u8, GuardTag>> {
    let p1 = p(1)?;
    let p2 = p(2)?;
    let p3 = p(3)?;
    let net = PetriNet::try_new(
        vec![p1, p2, p3],
        vec![
            Transition::try_atomic(
                t(1)?,
                vec![InputPort::dependency(p1, Some(g(1)?))],
                vec![p2],
                1,
            )
            .ok()?,
            Transition::try_atomic(
                t(2)?,
                vec![InputPort::dependency(p1, Some(g(2)?))],
                vec![p3],
                2,
            )
            .ok()?,
        ],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p2, vec![p3]).ok()
}

pub(super) fn two_writer_child_wf() -> Option<WorkflowNet<u8, GuardTag>> {
    let p1 = p(1)?;
    let p2 = p(2)?;
    let net = PetriNet::try_new(
        vec![p1, p2],
        vec![
            Transition::try_atomic(
                t(1)?,
                vec![InputPort::dependency(p1, Some(g(1)?))],
                vec![p2],
                10,
            )
            .ok()?,
            Transition::try_atomic(
                t(2)?,
                vec![InputPort::dependency(p1, Some(g(2)?))],
                vec![p2],
                11,
            )
            .ok()?,
        ],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

pub(super) fn child_with_mid_and_terminal() -> Option<WorkflowNet<u8, GuardTag>> {
    let p1 = p(1)?;
    let p2 = p(2)?;
    let p3 = p(3)?;
    let p4 = p(4)?;
    let net = PetriNet::try_new(
        vec![p1, p2, p3, p4],
        vec![
            Transition::try_atomic(t(1)?, vec![InputPort::dependency(p1, None)], vec![p2, p4], 10)
                .ok()?,
            Transition::try_atomic(t(2)?, vec![InputPort::dependency(p2, None)], vec![p3], 11)
                .ok()?,
        ],
    )
    .ok()?;
    WorkflowNet::try_new(net, p1, p3, vec![p4]).ok()
}

pub(super) fn multi_exit_child_wf(exit_reps: usize) -> Option<WorkflowNet<u8, GuardTag>> {
    let p1 = p(1)?;
    let p2 = p(2)?;
    let tr = Transition::try_atomic(
        t(1)?,
        vec![InputPort::dependency(p1, None)],
        vec![p2; exit_reps],
        2u8,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

pub(super) fn multi_mid_target_parent_wf(target_reps: usize) -> Option<WorkflowNet<u8, GuardTag>> {
    let p1 = p(1)?;
    let p2 = p(2)?;
    let p3 = p(3)?;
    let tr1 = Transition::try_atomic(
        t(1)?,
        vec![InputPort::dependency(p1, None)],
        vec![p2; target_reps],
        1u8,
    )
    .ok()?;
    let tr2 =
        Transition::try_atomic(t(2)?, vec![InputPort::dependency(p2, None)], vec![p3], 2u8).ok()?;
    let net = PetriNet::try_new(vec![p1, p2, p3], vec![tr1, tr2]).ok()?;
    WorkflowNet::try_new(net, p1, p3, Vec::new()).ok()
}

mod splice_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn formats_every_variant_with_diagnostic_details() {
                    let cases = [
                        (SpliceError::UnknownTargetTransition(TransitionId::const_new::<7>()), "7"),
                        (
                            SpliceError::PlaceLimitExceeded {
                                total: MAX_PLACES + 1,
                                max: MAX_PLACES,
                            },
                            "1025",
                        ),
                        (
                            SpliceError::TransitionLimitExceeded {
                                total: MAX_TRANSITIONS + 2,
                                max: MAX_TRANSITIONS,
                            },
                            "1026",
                        ),
                        (
                            SpliceError::OutputPortLimitExceeded {
                                transition: TransitionId::const_new::<3>(),
                                count: 66,
                                max: 64,
                            },
                            "66",
                        ),
                        (
                            SpliceError::TerminalInDegreeExceeded {
                                place: PlaceId::const_new::<5>(),
                                in_degree: 2,
                            },
                            "in-degree 2",
                        ),
                        (SpliceError::EmptyTargetOutputs, "at least one place"),
                        (SpliceError::UnknownTargetOutputPlace(PlaceId::const_new::<9>()), "9"),
                        (SpliceError::TargetOutputTargetsEntry(PlaceId::const_new::<1>()), "entry"),
                    ];
                    for (err, needle) in cases {
                        let rendered = err.to_string();
                        assert!(rendered.contains(needle));
                    }
                }
            }
        }
    }
}

mod splice_reservation {
    use super::*;

    mod default {
        use super::*;

        #[test]
        fn equals_empty_reservation() {
            assert_eq!(SpliceReservation::default(), SpliceReservation::empty());
        }
    }

    mod empty {
        use super::*;

        #[test]
        fn initializes_zero_reservations_and_unit_fanout() {
            let res = SpliceReservation::empty();
            assert_eq!(res.reserved_places(), &[]);
            assert_eq!(res.reserved_transitions(), &[]);
            assert_eq!(res.extra_logical_places(), 0);
            assert_eq!(res.extra_transitions(), 0);
            assert_eq!(res.extra_terminal_targets(), &[]);
            assert_eq!(res.exit_output_fanout(), ExitOutputFanout::ONE);
        }
    }

    mod with_reserved_places {
        use super::*;

        #[test]
        fn records_reserved_place_slice() {
            let places = [PlaceId::const_new::<3>(), PlaceId::const_new::<4>()];
            let res = SpliceReservation::empty().with_reserved_places(&places);
            assert_eq!(res.reserved_places(), &places);
        }
    }

    mod with_reserved_transitions {
        use super::*;

        #[test]
        fn records_reserved_transition_slice() {
            let trs = [TransitionId::const_new::<2>(), TransitionId::const_new::<5>()];
            let res = SpliceReservation::empty().with_reserved_transitions(&trs);
            assert_eq!(res.reserved_transitions(), &trs);
        }
    }

    mod with_extra_logical_places {
        use super::*;

        #[test]
        fn records_extra_logical_place_count() {
            let res = SpliceReservation::empty().with_extra_logical_places(17);
            assert_eq!(res.extra_logical_places(), 17);
        }
    }

    mod with_extra_transitions {
        use super::*;

        #[test]
        fn records_extra_transition_count() {
            let res = SpliceReservation::empty().with_extra_transitions(9);
            assert_eq!(res.extra_transitions(), 9);
        }
    }

    mod with_extra_terminal_targets {
        use super::*;

        #[test]
        fn records_ancestor_terminal_targets() {
            let terms = [PlaceId::const_new::<8>()];
            let res = SpliceReservation::empty().with_extra_terminal_targets(&terms);
            assert_eq!(res.extra_terminal_targets(), &terms);
        }
    }

    mod with_exit_output_fanout {
        use super::*;

        #[test]
        fn records_bounded_exit_output_fanout() {
            let fanout = ExitOutputFanout::const_new::<40>();
            let res = SpliceReservation::empty().with_exit_output_fanout(fanout);
            assert_eq!(res.exit_output_fanout(), fanout);
        }
    }

    mod reserved_places {
        use super::*;

        #[test]
        fn returns_configured_reserved_places() {
            let places = [PlaceId::const_new::<10>()];
            assert_eq!(
                SpliceReservation::empty().with_reserved_places(&places).reserved_places(),
                &places
            );
        }
    }

    mod reserved_transitions {
        use super::*;

        #[test]
        fn returns_configured_reserved_transitions() {
            let trs = [TransitionId::const_new::<11>()];
            assert_eq!(
                SpliceReservation::empty().with_reserved_transitions(&trs).reserved_transitions(),
                &trs
            );
        }
    }

    mod extra_logical_places {
        use super::*;

        #[test]
        fn returns_configured_extra_logical_places() {
            assert_eq!(
                SpliceReservation::empty().with_extra_logical_places(5).extra_logical_places(),
                5
            );
        }
    }

    mod extra_transitions {
        use super::*;

        #[test]
        fn returns_configured_extra_transitions() {
            assert_eq!(SpliceReservation::empty().with_extra_transitions(6).extra_transitions(), 6);
        }
    }

    mod extra_terminal_targets {
        use super::*;

        #[test]
        fn returns_configured_extra_terminal_targets() {
            let terms = [PlaceId::const_new::<12>()];
            assert_eq!(
                SpliceReservation::empty()
                    .with_extra_terminal_targets(&terms)
                    .extra_terminal_targets(),
                &terms
            );
        }
    }

    mod exit_output_fanout {
        use super::*;

        #[test]
        fn returns_configured_exit_output_fanout() {
            let fanout = ExitOutputFanout::const_new::<15>();
            assert_eq!(
                SpliceReservation::empty().with_exit_output_fanout(fanout).exit_output_fanout(),
                fanout
            );
        }
    }
}

mod spliced_workflow_net {
    use super::*;

    fn sample_spliced() -> Option<super::super::SplicedWorkflowNet<u8, GuardTag>> {
        let parent = simple_wf(1, 2, 1, 1)?;
        let child = child_with_mid_and_terminal()?;
        parent.splice(TransitionId::const_new::<1>(), &child).ok()
    }

    mod workflow {
        use super::*;

        #[test]
        fn borrows_resulting_workflow_net() {
            let spliced = sample_spliced();
            assert_eq!(spliced.as_ref().map(|s| s.workflow().net().places().len()), Some(5));
        }
    }

    mod into_workflow {
        use super::*;

        #[test]
        fn consumes_result_and_returns_identical_workflow() {
            let checked = sample_spliced().map(|s| {
                let expected = s.workflow().clone();
                assert_eq!(s.into_workflow(), expected);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod spliced_entry {
        use super::*;

        #[test]
        fn matches_mapped_child_entry_place() {
            let checked = sample_spliced().map(|s| {
                assert_eq!(s.spliced_entry(), s.place_map()[&PlaceId::const_new::<1>()]);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod place_map {
        use super::*;

        #[test]
        fn maps_every_non_exit_child_place_to_fresh_place() {
            let checked = sample_spliced().map(|s| {
                assert_eq!(s.place_map().len(), 3);
                assert!(!s.place_map().contains_key(&PlaceId::const_new::<3>()));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod transition_map {
        use super::*;

        #[test]
        fn maps_every_child_transition_to_fresh_transition() {
            let checked = sample_spliced().map(|s| {
                assert_eq!(s.transition_map().len(), 2);
                assert!(s.transition_map().contains_key(&TransitionId::const_new::<1>()));
                assert!(s.transition_map().contains_key(&TransitionId::const_new::<2>()));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod into_parts {
        use super::*;

        #[test]
        fn decomposes_into_matching_components() {
            let checked = sample_spliced().map(|s| {
                let expected = (
                    s.workflow().clone(),
                    s.spliced_entry(),
                    s.place_map().clone(),
                    s.transition_map().clone(),
                );
                assert_eq!(s.into_parts(), expected);
            });
            assert_eq!(checked, Some(()));
        }
    }
}

mod isolated_splice {
    use super::*;

    fn sample_isolated() -> Option<super::super::IsolatedSplice<u8, GuardTag>> {
        let parent = simple_wf(1, 2, 1, 1)?;
        let child = child_with_mid_and_terminal()?;
        parent.splice_isolated(TransitionId::const_new::<1>(), &child).ok()
    }

    mod workflow {
        use super::*;

        #[test]
        fn borrows_remapped_continuation_workflow() {
            let iso = sample_isolated();
            assert_eq!(iso.as_ref().map(|s| s.workflow().net().places().len()), Some(4));
        }
    }

    mod into_workflow {
        use super::*;

        #[test]
        fn consumes_result_and_returns_identical_continuation() {
            let checked = sample_isolated().map(|s| {
                let expected = s.workflow().clone();
                assert_eq!(s.into_workflow(), expected);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod spliced_entry {
        use super::*;

        #[test]
        fn equals_continuation_workflow_entry() {
            let checked = sample_isolated().map(|s| {
                assert_eq!(s.spliced_entry(), s.workflow().entry());
                assert_eq!(s.spliced_entry(), s.place_map()[&PlaceId::const_new::<1>()]);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod spliced_exit {
        use super::*;

        #[test]
        fn equals_continuation_workflow_exit() {
            let checked = sample_isolated().map(|s| {
                assert_eq!(s.spliced_exit(), s.workflow().exit());
                assert_eq!(s.spliced_exit(), s.place_map()[&PlaceId::const_new::<3>()]);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod target_outputs {
        use super::*;

        #[test]
        fn returns_declared_target_output_places() {
            let checked = sample_isolated().map(|s| {
                assert_eq!(s.target_outputs(), &[PlaceId::const_new::<2>()]);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod place_map {
        use super::*;

        #[test]
        fn maps_all_child_places_including_entry_and_exit() {
            let checked = sample_isolated().map(|s| {
                assert_eq!(s.place_map().len(), 4);
                assert!(s.place_map().contains_key(&PlaceId::const_new::<3>()));
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod transition_map {
        use super::*;

        #[test]
        fn maps_all_child_transitions() {
            let checked = sample_isolated().map(|s| {
                assert_eq!(s.transition_map().len(), 2);
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod into_parts {
        use super::*;

        #[test]
        fn decomposes_into_matching_components() {
            let checked = sample_isolated().map(|s| {
                let expected = (
                    s.workflow().clone(),
                    s.target_outputs().to_vec(),
                    s.place_map().clone(),
                    s.transition_map().clone(),
                );
                assert_eq!(s.into_parts(), expected);
            });
            assert_eq!(checked, Some(()));
        }
    }
}

mod workflow_net {
    use super::*;

    mod splice {
        use super::*;

        #[test]
        fn splices_valid_child_and_rejects_unknown_target_and_terminal_violation() {
            let checked = terminal_parent_wf()
                .zip(child_with_mid_and_terminal())
                .zip(two_writer_child_wf())
                .map(|((parent, child), bad_child)| {
                    assert_eq!(
                        parent.splice(TransitionId::const_new::<99>(), &child),
                        Err(SpliceError::UnknownTargetTransition(TransitionId::const_new::<99>()))
                    );
                    assert_eq!(
                        parent.splice(TransitionId::const_new::<2>(), &bad_child),
                        Err(SpliceError::TerminalInDegreeExceeded {
                            place: PlaceId::const_new::<3>(),
                            in_degree: 2,
                        })
                    );
                    let res = parent.splice(TransitionId::const_new::<2>(), &child);
                    assert!(res.is_ok());
                    if let Ok(spliced) = res {
                        assert_eq!(spliced.workflow().terminals().len(), 2);
                    }
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod splice_with_reservation {
        use super::*;

        #[test]
        fn rewrite_child_outputs_independently_rejects_physical_arity_overflow() {
            let c_exit = PlaceId::const_new::<2>();
            let p_exit = PlaceId::const_new::<2>();
            let child_outputs = vec![c_exit; 33];
            let target_outputs = [p_exit, p_exit];
            let place_map: PlaceMap = BTreeMap::new();
            assert_eq!(
                rewrite_child_outputs(
                    &child_outputs,
                    c_exit,
                    &target_outputs,
                    &place_map,
                    TransitionId::const_new::<1>(),
                ),
                Err(SpliceError::OutputPortLimitExceeded {
                    transition: TransitionId::const_new::<1>(),
                    count: 66,
                    max: MAX_OUTPUT_PLACES,
                })
            );
        }

        #[test]
        fn rejects_unknown_target_and_preserves_terminal_and_mid_outputs() {
            let checked = terminal_parent_wf()
                .zip(two_writer_child_wf())
                .zip(child_with_mid_and_terminal())
                .map(|((term_parent, bad_child), mid_child)| {
                    assert_eq!(
                        term_parent.splice_with_reservation(
                            TransitionId::const_new::<99>(),
                            &mid_child,
                            &SpliceReservation::empty(),
                        ),
                        Err(SpliceError::UnknownTargetTransition(TransitionId::const_new::<99>()))
                    );
                    assert_eq!(
                        term_parent.splice_with_reservation(
                            TransitionId::const_new::<2>(),
                            &bad_child,
                            &SpliceReservation::empty(),
                        ),
                        Err(SpliceError::TerminalInDegreeExceeded {
                            place: PlaceId::const_new::<3>(),
                            in_degree: 2,
                        })
                    );
                    let term_ok = term_parent.splice_with_reservation(
                        TransitionId::const_new::<2>(),
                        &mid_child,
                        &SpliceReservation::empty(),
                    );
                    assert!(term_ok.is_ok());
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_reserved_ids_budgets_ancestor_terminals_and_fanout() {
            let t1 = TransitionId::const_new::<1>();
            let checked = simple_wf(1, 2, 1, 1)
                .zip(simple_wf(1, 2, 1, 2))
                .zip(two_writer_child_wf())
                .zip(multi_exit_child_wf(2))
                .map(|(((parent, child), bad_child), double_child)| {
                    let res_p = [PlaceId::const_new::<3>()];
                    let res_t = [TransitionId::const_new::<2>()];
                    let res = SpliceReservation::empty()
                        .with_reserved_places(&res_p)
                        .with_reserved_transitions(&res_t);
                    let ok = parent.splice_with_reservation(t1, &child, &res);
                    assert!(ok.is_ok());
                    if let Ok(spliced) = ok {
                        assert_ne!(spliced.spliced_entry(), PlaceId::const_new::<3>());
                        assert_ne!(spliced.transition_map()[&t1], TransitionId::const_new::<2>());
                    }
                    let place_res =
                        SpliceReservation::empty().with_extra_logical_places(MAX_PLACES - 2);
                    assert_eq!(
                        parent.splice_with_reservation(t1, &child, &place_res),
                        Err(SpliceError::PlaceLimitExceeded {
                            total: MAX_PLACES + 1,
                            max: MAX_PLACES
                        })
                    );
                    let tr_res =
                        SpliceReservation::empty().with_extra_transitions(MAX_TRANSITIONS - 1);
                    assert_eq!(
                        parent.splice_with_reservation(t1, &child, &tr_res),
                        Err(SpliceError::TransitionLimitExceeded {
                            total: MAX_TRANSITIONS + 1,
                            max: MAX_TRANSITIONS,
                        })
                    );
                    let ancestor = [PlaceId::const_new::<77>()];
                    let anc_res = SpliceReservation::empty().with_extra_terminal_targets(&ancestor);
                    assert_eq!(
                        parent.splice_with_reservation(t1, &bad_child, &anc_res),
                        Err(SpliceError::TerminalInDegreeExceeded {
                            place: PlaceId::const_new::<77>(),
                            in_degree: 2,
                        })
                    );
                    let ok_fanout = SpliceReservation::empty()
                        .with_exit_output_fanout(ExitOutputFanout::const_new::<32>());
                    assert!(parent.splice_with_reservation(t1, &double_child, &ok_fanout).is_ok());
                    let over_fanout = SpliceReservation::empty()
                        .with_exit_output_fanout(ExitOutputFanout::const_new::<33>());
                    assert_eq!(
                        parent.splice_with_reservation(t1, &double_child, &over_fanout),
                        Err(SpliceError::OutputPortLimitExceeded {
                            transition: t1,
                            count: 66,
                            max: MAX_OUTPUT_PLACES,
                        })
                    );
                    let all_p: Vec<PlaceId> = (1u16..=4096).filter_map(p).collect();
                    let place_exhaust_res = SpliceReservation::empty().with_reserved_places(&all_p);
                    assert_eq!(
                        parent.splice_with_reservation(t1, &child, &place_exhaust_res),
                        Err(SpliceError::PlaceLimitExceeded { total: 4097, max: MAX_PLACES })
                    );
                    let all_t: Vec<TransitionId> = (1u16..=4096).filter_map(t).collect();
                    let transition_exhaust_res =
                        SpliceReservation::empty().with_reserved_transitions(&all_t);
                    assert_eq!(
                        parent.splice_with_reservation(t1, &child, &transition_exhaust_res),
                        Err(SpliceError::TransitionLimitExceeded {
                            total: 4097,
                            max: MAX_TRANSITIONS,
                        })
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_multi_target_unit_fanout_physical_output_limit() {
            let t1 = TransitionId::const_new::<1>();
            for use_exit_place in [false, true] {
                let ok_parent = if use_exit_place {
                    multi_exit_child_wf(2)
                } else {
                    multi_mid_target_parent_wf(2)
                };
                let ok_checked = ok_parent.zip(multi_exit_child_wf(32)).map(|(parent, child)| {
                    let res =
                        parent.splice_with_reservation(t1, &child, &SpliceReservation::empty());
                    assert!(res.is_ok());
                    if let Ok(spliced) = res {
                        let output_len = spliced
                            .transition_map()
                            .get(&t1)
                            .copied()
                            .and_then(|id| spliced.workflow().net().transition(id))
                            .map(|tr| tr.outputs().len());
                        assert_eq!(output_len, Some(64));
                    }
                });
                assert_eq!(ok_checked, Some(()));

                for (target_reps, child_exit_reps, expected_count) in [(5, 13, 65), (2, 33, 66)] {
                    let err_parent = if use_exit_place {
                        multi_exit_child_wf(target_reps)
                    } else {
                        multi_mid_target_parent_wf(target_reps)
                    };
                    let err_checked = err_parent.zip(multi_exit_child_wf(child_exit_reps)).map(
                        |(parent, child)| {
                            assert_eq!(
                                parent.splice_with_reservation(
                                    t1,
                                    &child,
                                    &SpliceReservation::empty(),
                                ),
                                Err(SpliceError::OutputPortLimitExceeded {
                                    transition: t1,
                                    count: expected_count,
                                    max: MAX_OUTPUT_PLACES,
                                })
                            );
                        },
                    );
                    assert_eq!(err_checked, Some(()));
                }
            }
        }

        #[test]
        fn propagates_output_port_limit_exceeded_from_rewrite_child_outputs_during_assembly() {
            use crate::{TransitionMap, splice::assemble_spliced_workflow};

            let checked = multi_mid_target_parent_wf(1).zip(multi_exit_child_wf(33)).map(
                |(parent, child)| {
                    let p_exit = PlaceId::const_new::<2>();
                    let target_outputs = [p_exit, p_exit];
                    let mut place_map = PlaceMap::new();
                    let _ = place_map.insert(child.entry(), PlaceId::const_new::<10>());
                    let mut transition_map = TransitionMap::new();
                    let _ = transition_map
                        .insert(TransitionId::const_new::<1>(), TransitionId::const_new::<10>());
                    assert_eq!(
                        assemble_spliced_workflow(
                            &parent,
                            TransitionId::const_new::<1>(),
                            &target_outputs,
                            &child,
                            vec![PlaceId::const_new::<10>()],
                            place_map,
                            transition_map,
                        ),
                        Err(SpliceError::OutputPortLimitExceeded {
                            transition: TransitionId::const_new::<1>(),
                            count: 66,
                            max: MAX_OUTPUT_PLACES,
                        })
                    );
                },
            );
            assert_eq!(checked, Some(()));
        }
    }

    mod splice_isolated {
        use super::*;

        #[test]
        fn isolates_child_leaving_parent_unchanged_and_rejects_unknown_target() {
            let checked = terminal_parent_wf().zip(simple_wf(1, 2, 1, 9)).map(|(parent, child)| {
                assert_eq!(
                    parent.splice_isolated(TransitionId::const_new::<99>(), &child),
                    Err(SpliceError::UnknownTargetTransition(TransitionId::const_new::<99>()))
                );
                let res = parent.splice_isolated(TransitionId::const_new::<2>(), &child);
                assert!(res.is_ok());
                if let Ok(iso) = res {
                    assert_eq!(iso.target_outputs(), &[PlaceId::const_new::<3>()]);
                    let parent_places: BTreeSet<PlaceId> =
                        parent.net().places().iter().copied().collect();
                    for &fp in iso.workflow().net().places() {
                        assert!(!parent_places.contains(&fp));
                    }
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod splice_isolated_with_reservation {
        use super::*;

        #[test]
        fn validates_explicit_target_outputs_and_reservations() {
            let checked = terminal_parent_wf().zip(simple_wf(1, 2, 1, 9)).map(|(parent, child)| {
                assert_eq!(
                    parent.splice_isolated_with_reservation(
                        TransitionId::const_new::<99>(),
                        &child,
                        &[PlaceId::const_new::<3>()],
                        &SpliceReservation::empty(),
                    ),
                    Err(SpliceError::UnknownTargetTransition(TransitionId::const_new::<99>()))
                );
                assert_eq!(
                    parent.splice_isolated_with_reservation(
                        TransitionId::const_new::<2>(),
                        &child,
                        &[],
                        &SpliceReservation::empty(),
                    ),
                    Err(SpliceError::EmptyTargetOutputs)
                );
                assert_eq!(
                    parent.splice_isolated_with_reservation(
                        TransitionId::const_new::<2>(),
                        &child,
                        &[PlaceId::const_new::<99>()],
                        &SpliceReservation::empty(),
                    ),
                    Err(SpliceError::UnknownTargetOutputPlace(PlaceId::const_new::<99>()))
                );
                assert_eq!(
                    parent.splice_isolated_with_reservation(
                        TransitionId::const_new::<2>(),
                        &child,
                        &[PlaceId::const_new::<1>()],
                        &SpliceReservation::empty(),
                    ),
                    Err(SpliceError::TargetOutputTargetsEntry(PlaceId::const_new::<1>()))
                );
                assert_eq!(
                    parent.splice_isolated_with_reservation(
                        TransitionId::const_new::<2>(),
                        &child,
                        &[PlaceId::const_new::<3>(), PlaceId::const_new::<3>()],
                        &SpliceReservation::empty(),
                    ),
                    Err(SpliceError::TerminalInDegreeExceeded {
                        place: PlaceId::const_new::<3>(),
                        in_degree: 2,
                    })
                );
                let all_p: Vec<PlaceId> = (1u16..=4096).filter_map(p).collect();
                assert_eq!(
                    parent.splice_isolated_with_reservation(
                        TransitionId::const_new::<2>(),
                        &child,
                        &[PlaceId::const_new::<3>()],
                        &SpliceReservation::empty().with_reserved_places(&all_p),
                    ),
                    Err(SpliceError::PlaceLimitExceeded { total: 4098, max: MAX_PLACES })
                );
                let all_t: Vec<TransitionId> = (1u16..=4096).filter_map(t).collect();
                assert_eq!(
                    parent.splice_isolated_with_reservation(
                        TransitionId::const_new::<2>(),
                        &child,
                        &[PlaceId::const_new::<3>()],
                        &SpliceReservation::empty().with_reserved_transitions(&all_t),
                    ),
                    Err(SpliceError::TransitionLimitExceeded { total: 4097, max: MAX_TRANSITIONS })
                );
                let ok = parent.splice_isolated_with_reservation(
                    TransitionId::const_new::<2>(),
                    &child,
                    &[PlaceId::const_new::<3>()],
                    &SpliceReservation::empty(),
                );
                assert!(ok.is_ok());
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_budgets_ancestor_terminals_non_unit_fanout_and_terminals() {
            let t1 = TransitionId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let checked = simple_wf(1, 2, 1, 1)
                .zip(simple_wf(1, 2, 1, 2))
                .zip(two_writer_child_wf())
                .zip(child_with_mid_and_terminal())
                .zip(multi_exit_child_wf(2))
                .map(|((((parent, child), bad_child), mid_child), double_child)| {
                    let place_res =
                        SpliceReservation::empty().with_extra_logical_places(MAX_PLACES - 2);
                    assert_eq!(
                        parent.splice_isolated_with_reservation(t1, &child, &[p2], &place_res),
                        Err(SpliceError::PlaceLimitExceeded {
                            total: MAX_PLACES + 1,
                            max: MAX_PLACES,
                        })
                    );
                    let tr_res =
                        SpliceReservation::empty().with_extra_transitions(MAX_TRANSITIONS - 1);
                    assert_eq!(
                        parent.splice_isolated_with_reservation(t1, &child, &[p2], &tr_res),
                        Err(SpliceError::TransitionLimitExceeded {
                            total: MAX_TRANSITIONS + 1,
                            max: MAX_TRANSITIONS,
                        })
                    );
                    let ancestor = [PlaceId::const_new::<77>()];
                    let anc_res = SpliceReservation::empty().with_extra_terminal_targets(&ancestor);
                    assert_eq!(
                        parent.splice_isolated_with_reservation(t1, &bad_child, &[p2], &anc_res),
                        Err(SpliceError::TerminalInDegreeExceeded {
                            place: PlaceId::const_new::<77>(),
                            in_degree: 2,
                        })
                    );
                    let ok_fanout = SpliceReservation::empty()
                        .with_exit_output_fanout(ExitOutputFanout::const_new::<32>());
                    assert!(
                        parent
                            .splice_isolated_with_reservation(t1, &double_child, &[p2], &ok_fanout,)
                            .is_ok()
                    );
                    let over_fanout = SpliceReservation::empty()
                        .with_exit_output_fanout(ExitOutputFanout::const_new::<33>());
                    assert_eq!(
                        parent.splice_isolated_with_reservation(
                            t1,
                            &double_child,
                            &[p2],
                            &over_fanout,
                        ),
                        Err(SpliceError::OutputPortLimitExceeded {
                            transition: t1,
                            count: 66,
                            max: MAX_OUTPUT_PLACES,
                        })
                    );
                    let mid_ok = parent.splice_isolated_with_reservation(
                        t1,
                        &mid_child,
                        &[p2],
                        &SpliceReservation::empty(),
                    );
                    assert!(mid_ok.is_ok());
                    if let Ok(iso) = mid_ok {
                        assert_eq!(iso.workflow().terminals().len(), 1);
                    }
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn enforces_multi_target_unit_fanout_physical_output_limit() {
            let t1 = TransitionId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            for target_place in [p2, p3] {
                let ok_checked = multi_mid_target_parent_wf(1).zip(multi_exit_child_wf(32)).map(
                    |(parent, child)| {
                        let target_outputs = [target_place, target_place];
                        let res = parent.splice_isolated_with_reservation(
                            t1,
                            &child,
                            &target_outputs,
                            &SpliceReservation::empty(),
                        );
                        assert!(res.is_ok());
                        if let Ok(iso) = res {
                            assert_eq!(iso.target_outputs(), target_outputs.as_slice());
                        }
                    },
                );
                assert_eq!(ok_checked, Some(()));

                for (target_reps, child_exit_reps, expected_count) in [(5, 13, 65), (2, 33, 66)] {
                    let err_checked = multi_mid_target_parent_wf(1)
                        .zip(multi_exit_child_wf(child_exit_reps))
                        .map(|(parent, child)| {
                            let target_outputs = vec![target_place; target_reps];
                            assert_eq!(
                                parent.splice_isolated_with_reservation(
                                    t1,
                                    &child,
                                    &target_outputs,
                                    &SpliceReservation::empty(),
                                ),
                                Err(SpliceError::OutputPortLimitExceeded {
                                    transition: t1,
                                    count: expected_count,
                                    max: MAX_OUTPUT_PLACES,
                                })
                            );
                        });
                    assert_eq!(err_checked, Some(()));
                }
            }
        }

        #[test]
        fn rejects_colliding_remapped_entry_and_exit_endpoints_during_assembly() {
            use crate::{TransitionMap, splice::assemble_isolated_splice};

            let checked = multi_exit_child_wf(1).map(|child| {
                let p_same = PlaceId::const_new::<10>();
                let mut place_map = PlaceMap::new();
                let _ = place_map.insert(child.entry(), p_same);
                let _ = place_map.insert(child.exit(), p_same);
                let mut transition_map = TransitionMap::new();
                let _ = transition_map
                    .insert(TransitionId::const_new::<1>(), TransitionId::const_new::<10>());
                assert_eq!(
                    assemble_isolated_splice(
                        &child,
                        &[PlaceId::const_new::<2>()],
                        2,
                        vec![p_same],
                        place_map,
                        transition_map,
                    ),
                    Err(SpliceError::PlaceLimitExceeded { total: 4, max: MAX_PLACES })
                );
            });
            assert_eq!(checked, Some(()));
        }
    }
}
