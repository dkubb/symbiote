#[path = "../common/splice_test_support.rs"]
mod common_support;

use alloc::collections::BTreeSet;
use alloc::string::ToString;
use alloc::vec;

use common_support::{
    chain_wf, child_with_mid_and_terminal, multi_exit_child_wf, multi_mid_target_parent_wf,
    parallel_wf, simple_wf, terminal_parent_wf, two_writer_child_wf,
};
use symbiote_petri::{
    ExitOutputFanout, GuardTag, IsolatedSplice, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS,
    PlaceId, SpliceError, SpliceReservation, SplicedWorkflowNet, Transition, TransitionId,
    WorkflowNet,
};

mod splice_error {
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
                        SpliceError::PlaceLimitExceeded { total: MAX_PLACES + 1, max: MAX_PLACES },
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
            assert_eq!(res.extra_terminal_targets(), &[]);
            assert_eq!(res.exit_output_fanout(), ExitOutputFanout::ONE);
        }
    }

    mod for_siblings {
        use super::*;

        #[test]
        fn reserves_every_identifier_of_every_sibling() {
            let checked = chain_wf(3, 3, 2)
                .zip(simple_wf(9, 7, 8, 1))
                .zip(simple_wf(1, 2, 1, 1))
                .zip(chain_wf(1, 3, 1))
                .map(|(((first, second), parent), child)| {
                    let reservation = SpliceReservation::for_siblings([&first, &second]);
                    let spliced = parent.splice_with_reservation(
                        TransitionId::const_new::<1>(),
                        &child,
                        &reservation,
                    );
                    assert!(spliced.is_ok());
                    if let Ok(spliced) = spliced {
                        let reserved_places: BTreeSet<PlaceId> = first
                            .net()
                            .places()
                            .iter()
                            .chain(second.net().places().iter())
                            .copied()
                            .collect();
                        let reserved_trs: BTreeSet<TransitionId> = first
                            .net()
                            .transitions()
                            .iter()
                            .chain(second.net().transitions().iter())
                            .map(Transition::id)
                            .collect();
                        for mapped_p in spliced.place_map().values() {
                            assert!(!reserved_places.contains(mapped_p));
                        }
                        for mapped_t in spliced.transition_map().values() {
                            assert!(!reserved_trs.contains(mapped_t));
                        }
                    }
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn of_no_siblings_is_empty() {
            let none: [&WorkflowNet<u8, GuardTag>; 0] = [];
            assert_eq!(SpliceReservation::for_siblings(none), SpliceReservation::empty());
        }

        #[test]
        fn never_runs_out_of_identifiers_at_the_worst_sibling_shape() {
            let checked = (|| -> Option<()> {
                let parent = simple_wf(1, 2, 1, 1)?;
                let child = simple_wf(1, 2, 1, 2)?;
                let mut siblings = Vec::with_capacity(1022);
                for idx in 0..1021u16 {
                    siblings.push(simple_wf(3 + 2 * idx, 4 + 2 * idx, 2 + idx, 1)?);
                }
                let max_res = SpliceReservation::for_siblings(siblings.iter());
                let isolated = parent.splice_isolated_with_reservation(
                    TransitionId::const_new::<1>(),
                    &child,
                    &[PlaceId::const_new::<2>()],
                    &max_res,
                );
                assert!(isolated.is_ok());
                if let Ok(isolated) = isolated {
                    let mapped: Vec<u16> =
                        isolated.place_map().values().map(|id| id.as_u16()).collect();
                    assert_eq!(mapped, vec![2045u16, 2046]);
                    let mapped_trs: Vec<u16> =
                        isolated.transition_map().values().map(|id| id.as_u16()).collect();
                    assert_eq!(mapped_trs, vec![1023u16]);
                }

                // Adding one more two-place sibling pushes logical places to 1025 > MAX_PLACES.
                siblings.push(simple_wf(2045, 2046, 1023, 1)?);
                let over_res = SpliceReservation::for_siblings(siblings.iter());
                assert_eq!(
                    parent.splice_isolated_with_reservation(
                        TransitionId::const_new::<1>(),
                        &child,
                        &[PlaceId::const_new::<2>()],
                        &over_res,
                    ),
                    Err(SpliceError::PlaceLimitExceeded { total: MAX_PLACES + 1, max: MAX_PLACES })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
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

    fn sample_spliced() -> Option<SplicedWorkflowNet<u8, GuardTag>> {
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

    fn sample_isolated() -> Option<IsolatedSplice<u8, GuardTag>> {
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
                .zip(simple_wf(3, 4, 2, 5))
                .zip(chain_wf(3, 1023, 2))
                .zip(parallel_wf(1023))
                .map(|((((((parent, child), bad_child), double_child), sibling), wide), busy)| {
                    let res = SpliceReservation::for_siblings([&sibling]);
                    let ok = parent.splice_with_reservation(t1, &child, &res);
                    assert!(ok.is_ok());
                    if let Ok(spliced) = ok {
                        assert_ne!(spliced.spliced_entry(), PlaceId::const_new::<3>());
                        assert_ne!(spliced.transition_map()[&t1], TransitionId::const_new::<2>());
                    }
                    let place_res = SpliceReservation::for_siblings([&wide]);
                    assert_eq!(
                        parent.splice_with_reservation(t1, &child, &place_res),
                        Err(SpliceError::PlaceLimitExceeded {
                            total: MAX_PLACES + 1,
                            max: MAX_PLACES
                        })
                    );
                    let tr_res = SpliceReservation::for_siblings([&busy]);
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
        fn mixed_exit_and_non_exit_rewrite_preserves_distinct_repeated_target_order() {
            use symbiote_petri::{InputPort, PetriNet};

            let [p1, p2, p3, p4] = [
                PlaceId::const_new::<1>(),
                PlaceId::const_new::<2>(),
                PlaceId::const_new::<3>(),
                PlaceId::const_new::<4>(),
            ];
            let [t1, t2, t3] = [
                TransitionId::const_new::<1>(),
                TransitionId::const_new::<2>(),
                TransitionId::const_new::<3>(),
            ];
            // Parent target t1 writes distinct repeated targets [p2, p2, p4]; both p2 and p4 drain to p3.
            let parent = Transition::try_atomic(
                t1,
                vec![InputPort::<GuardTag>::dependency(p1, None)],
                vec![p2, p2, p4],
                1u8,
            )
            .ok()
            .zip(
                Transition::try_atomic(
                    t2,
                    vec![InputPort::<GuardTag>::dependency(p2, None)],
                    vec![p3],
                    2u8,
                )
                .ok(),
            )
            .zip(
                Transition::try_atomic(
                    t3,
                    vec![InputPort::<GuardTag>::dependency(p4, None)],
                    vec![p3],
                    3u8,
                )
                .ok(),
            )
            .and_then(|((tr1, tr2), tr3)| {
                PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr1, tr2, tr3]).ok()
            })
            .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok());

            // Child t1 writes interleaved [p2, p3, p2, p3] (p2 interior, p3 exit); t2 drains p2 -> p3.
            let child = Transition::try_atomic(
                t1,
                vec![InputPort::<GuardTag>::dependency(p1, None)],
                vec![p2, p3, p2, p3],
                10u8,
            )
            .ok()
            .zip(
                Transition::try_atomic(
                    t2,
                    vec![InputPort::<GuardTag>::dependency(p2, None)],
                    vec![p3],
                    11u8,
                )
                .ok(),
            )
            .and_then(|(tr1, tr2)| PetriNet::try_new(vec![p1, p2, p3], vec![tr1, tr2]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok());

            let checked = parent.zip(child).map(|(parent, child)| {
                let res = parent.splice_with_reservation(t1, &child, &SpliceReservation::empty());
                assert!(res.is_ok());
                if let Ok(spliced) = res {
                    // Parent uses places {1,2,3,4} and transitions {1,2,3}; child non-exit places
                    // in declaration order [p1, p2] receive fresh IDs [5, 6] and t1 receives 4.
                    let mapped_place = PlaceId::const_new::<6>();
                    let mapped_tr = TransitionId::const_new::<4>();
                    assert_eq!(spliced.place_map().get(&p2), Some(&mapped_place));
                    assert_eq!(spliced.transition_map().get(&t1), Some(&mapped_tr));
                    assert_eq!(
                        spliced.workflow().net().transition(mapped_tr).map(Transition::outputs),
                        Some(&[mapped_place, p2, p2, p4, mapped_place, p2, p2, p4][..])
                    );
                }
            });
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
                .zip(chain_wf(3, 1023, 2))
                .zip(parallel_wf(1023))
                .map(
                    |((((((parent, child), bad_child), mid_child), double_child), wide), busy)| {
                        let place_res = SpliceReservation::for_siblings([&wide]);
                        assert_eq!(
                            parent.splice_isolated_with_reservation(t1, &child, &[p2], &place_res),
                            Err(SpliceError::PlaceLimitExceeded {
                                total: MAX_PLACES + 1,
                                max: MAX_PLACES,
                            })
                        );
                        let tr_res = SpliceReservation::for_siblings([&busy]);
                        assert_eq!(
                            parent.splice_isolated_with_reservation(t1, &child, &[p2], &tr_res),
                            Err(SpliceError::TransitionLimitExceeded {
                                total: MAX_TRANSITIONS + 1,
                                max: MAX_TRANSITIONS,
                            })
                        );
                        let ancestor = [PlaceId::const_new::<77>()];
                        let anc_res =
                            SpliceReservation::empty().with_extra_terminal_targets(&ancestor);
                        assert_eq!(
                            parent.splice_isolated_with_reservation(
                                t1,
                                &bad_child,
                                &[p2],
                                &anc_res
                            ),
                            Err(SpliceError::TerminalInDegreeExceeded {
                                place: PlaceId::const_new::<77>(),
                                in_degree: 2,
                            })
                        );
                        let ok_fanout = SpliceReservation::empty()
                            .with_exit_output_fanout(ExitOutputFanout::const_new::<32>());
                        assert!(
                            parent
                                .splice_isolated_with_reservation(
                                    t1,
                                    &double_child,
                                    &[p2],
                                    &ok_fanout,
                                )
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
                    },
                );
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
    }
}
