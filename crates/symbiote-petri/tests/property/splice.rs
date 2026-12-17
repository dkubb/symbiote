use alloc::collections::BTreeMap;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroU8;

use proptest::prelude::*;

use super::tests::{
    child_with_mid_and_terminal, g, multi_exit_child_wf, multi_mid_target_parent_wf, p, simple_wf,
    t, terminal_parent_wf, two_writer_child_wf,
};
use super::{PlaceMap, SpliceError, SpliceReservation, rewrite_child_outputs};
use crate::id::{ExitOutputFanout, GuardTag, PlaceId, TransitionId};
use crate::net::{MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet, Transition};
use crate::port::InputPort;
use crate::workflow::WorkflowNet;

mod splice_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                proptest! {
                    #[test]
                    fn renders_non_empty_messages_with_numeric_ids(
                        id_raw in 1u16..=4096u16,
                        count in 2usize..=512usize,
                    ) {
                        if let (Some(place), Some(tr)) = (p(id_raw), t(id_raw)) {
                            let variants = [
                                SpliceError::UnknownTargetTransition(tr),
                                SpliceError::PlaceLimitExceeded {
                                    total: count,
                                    max: MAX_PLACES,
                                },
                                SpliceError::TransitionLimitExceeded {
                                    total: count,
                                    max: MAX_TRANSITIONS,
                                },
                                SpliceError::OutputPortLimitExceeded {
                                    transition: tr,
                                    count,
                                    max: MAX_OUTPUT_PLACES,
                                },
                                SpliceError::TerminalInDegreeExceeded {
                                    place,
                                    in_degree: count,
                                },
                                SpliceError::EmptyTargetOutputs,
                                SpliceError::UnknownTargetOutputPlace(place),
                                SpliceError::TargetOutputTargetsEntry(place),
                            ];
                            for err in variants {
                                prop_assert!(!err.to_string().is_empty());
                            }
                        }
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

        proptest! {
            #[test]
            fn default_matches_empty_invariant(_dummy in 0u8..=4u8) {
                prop_assert_eq!(SpliceReservation::default(), SpliceReservation::empty());
            }
        }
    }

    mod empty {
        use super::*;

        proptest! {
            #[test]
            fn always_starts_with_unit_fanout_and_zero_budgets(_dummy in 0u8..=4u8) {
                let res = SpliceReservation::empty();
                prop_assert_eq!(res.exit_output_fanout(), ExitOutputFanout::ONE);
                prop_assert_eq!(res.extra_logical_places(), 0);
                prop_assert_eq!(res.extra_transitions(), 0);
            }
        }
    }

    mod with_reserved_places {
        use super::*;

        proptest! {
            #[test]
            fn preserves_supplied_place_slice(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                let places: Vec<PlaceId> = raws.into_iter().filter_map(p).collect();
                let res = SpliceReservation::empty().with_reserved_places(&places);
                prop_assert_eq!(res.reserved_places(), places.as_slice());
            }
        }
    }

    mod with_reserved_transitions {
        use super::*;

        proptest! {
            #[test]
            fn preserves_supplied_transition_slice(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                let trs: Vec<TransitionId> = raws.into_iter().filter_map(t).collect();
                let res = SpliceReservation::empty().with_reserved_transitions(&trs);
                prop_assert_eq!(res.reserved_transitions(), trs.as_slice());
            }
        }
    }

    mod with_extra_logical_places {
        use super::*;

        proptest! {
            #[test]
            fn preserves_supplied_count(count in 0usize..=512usize) {
                let res = SpliceReservation::empty().with_extra_logical_places(count);
                prop_assert_eq!(res.extra_logical_places(), count);
            }
        }
    }

    mod with_extra_transitions {
        use super::*;

        proptest! {
            #[test]
            fn preserves_supplied_count(count in 0usize..=512usize) {
                let res = SpliceReservation::empty().with_extra_transitions(count);
                prop_assert_eq!(res.extra_transitions(), count);
            }
        }
    }

    mod with_extra_terminal_targets {
        use super::*;

        proptest! {
            #[test]
            fn preserves_supplied_terminal_slice(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                let terms: Vec<PlaceId> = raws.into_iter().filter_map(p).collect();
                let res = SpliceReservation::empty().with_extra_terminal_targets(&terms);
                prop_assert_eq!(res.extra_terminal_targets(), terms.as_slice());
            }
        }
    }

    mod with_exit_output_fanout {
        use super::*;

        proptest! {
            #[test]
            fn preserves_supplied_bounded_fanout(raw in 1u8..=64u8) {
                if let Some(nz) = NonZeroU8::new(raw)
                    && let Ok(fanout) = ExitOutputFanout::try_new(nz)
                {
                    let res = SpliceReservation::empty().with_exit_output_fanout(fanout);
                    prop_assert_eq!(res.exit_output_fanout(), fanout);
                }
            }
        }
    }

    mod reserved_places {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_reserved_places(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                let places: Vec<PlaceId> = raws.into_iter().filter_map(p).collect();
                let res = SpliceReservation::empty().with_reserved_places(&places);
                prop_assert_eq!(res.reserved_places(), places.as_slice());
            }
        }
    }

    mod reserved_transitions {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_reserved_transitions(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                let trs: Vec<TransitionId> = raws.into_iter().filter_map(t).collect();
                let res = SpliceReservation::empty().with_reserved_transitions(&trs);
                prop_assert_eq!(res.reserved_transitions(), trs.as_slice());
            }
        }
    }

    mod extra_logical_places {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_extra_logical_places(count in 0usize..=512usize) {
                prop_assert_eq!(
                    SpliceReservation::empty()
                        .with_extra_logical_places(count)
                        .extra_logical_places(),
                    count
                );
            }
        }
    }

    mod extra_transitions {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_extra_transitions(count in 0usize..=512usize) {
                prop_assert_eq!(
                    SpliceReservation::empty().with_extra_transitions(count).extra_transitions(),
                    count
                );
            }
        }
    }

    mod extra_terminal_targets {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_extra_terminal_targets(raws in prop::collection::vec(1u16..=512, 0..=8)) {
                let terms: Vec<PlaceId> = raws.into_iter().filter_map(p).collect();
                prop_assert_eq!(
                    SpliceReservation::empty()
                        .with_extra_terminal_targets(&terms)
                        .extra_terminal_targets(),
                    terms.as_slice()
                );
            }
        }
    }

    mod exit_output_fanout {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_exit_output_fanout(raw in 1u8..=64u8) {
                if let Some(nz) = NonZeroU8::new(raw)
                    && let Ok(fanout) = ExitOutputFanout::try_new(nz)
                {
                    prop_assert_eq!(
                        SpliceReservation::empty()
                            .with_exit_output_fanout(fanout)
                            .exit_output_fanout(),
                        fanout
                    );
                }
            }
        }
    }
}

mod spliced_workflow_net {
    use super::*;

    mod workflow {
        use super::*;

        proptest! {
            #[test]
            fn preserves_parent_endpoints(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(spliced) = parent.splice(tid, &child)
                {
                    prop_assert_eq!(spliced.workflow().endpoints(), parent.endpoints());
                }
            }
        }
    }

    mod into_workflow {
        use super::*;

        proptest! {
            #[test]
            fn equals_borrowed_workflow(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(spliced) = parent.splice(tid, &child)
                {
                    let expected = spliced.workflow().clone();
                    prop_assert_eq!(spliced.into_workflow(), expected);
                }
            }
        }
    }

    mod spliced_entry {
        use super::*;

        proptest! {
            #[test]
            fn is_fresh_and_disjoint_from_parent(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(spliced) = parent.splice(tid, &child)
                {
                    prop_assert!(!parent.net().has_place(spliced.spliced_entry()));
                    prop_assert!(spliced.workflow().net().has_place(spliced.spliced_entry()));
                }
            }
        }
    }

    mod place_map {
        use super::*;

        proptest! {
            #[test]
            fn excludes_child_exit_and_avoids_parent_places(
                p_base in 1u16..=500u16,
                c_base in 1u16..=500u16,
            ) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(spliced) = parent.splice(tid, &child)
                {
                    prop_assert!(!spliced.place_map().contains_key(&child.exit()));
                    for &mapped in spliced.place_map().values() {
                        prop_assert!(!parent.net().has_place(mapped));
                    }
                }
            }
        }
    }

    mod transition_map {
        use super::*;

        proptest! {
            #[test]
            fn maps_child_transitions_disjoint_from_parent(
                p_base in 1u16..=500u16,
                c_base in 1u16..=500u16,
            ) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(spliced) = parent.splice(tid, &child)
                {
                    for &mapped in spliced.transition_map().values() {
                        prop_assert!(parent.net().transition(mapped).is_none());
                    }
                }
            }
        }
    }

    mod into_parts {
        use super::*;

        proptest! {
            #[test]
            fn preserves_all_four_fields(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(spliced) = parent.splice(tid, &child)
                {
                    let expected = (
                        spliced.workflow().clone(),
                        spliced.spliced_entry(),
                        spliced.place_map().clone(),
                        spliced.transition_map().clone(),
                    );
                    prop_assert_eq!(spliced.into_parts(), expected);
                }
            }
        }
    }
}

mod isolated_splice {
    use super::*;

    mod workflow {
        use super::*;

        proptest! {
            #[test]
            fn produces_independently_valid_continuation(
                p_base in 1u16..=500u16,
                c_base in 1u16..=500u16,
            ) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(iso) = parent.splice_isolated(tid, &child)
                {
                    let wf = iso.workflow();
                    let re_net = PetriNet::try_new(
                        wf.net().places().to_vec(),
                        wf.net().transitions().to_vec(),
                    );
                    prop_assert!(re_net.is_ok());
                    if let Ok(net) = re_net {
                        prop_assert_eq!(
                            WorkflowNet::try_new(net, wf.entry(), wf.exit(), wf.terminals().to_vec()),
                            Ok(wf.clone())
                        );
                    }
                }
            }
        }
    }

    mod into_workflow {
        use super::*;

        proptest! {
            #[test]
            fn equals_borrowed_continuation_workflow(
                p_base in 1u16..=500u16,
                c_base in 1u16..=500u16,
            ) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(iso) = parent.splice_isolated(tid, &child)
                {
                    let expected = iso.workflow().clone();
                    prop_assert_eq!(iso.into_workflow(), expected);
                }
            }
        }
    }

    mod spliced_entry {
        use super::*;

        proptest! {
            #[test]
            fn equals_remapped_child_entry(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(iso) = parent.splice_isolated(tid, &child)
                {
                    prop_assert_eq!(iso.spliced_entry(), iso.place_map()[&child.entry()]);
                    prop_assert!(!parent.net().has_place(iso.spliced_entry()));
                }
            }
        }
    }

    mod spliced_exit {
        use super::*;

        proptest! {
            #[test]
            fn equals_remapped_child_exit(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(iso) = parent.splice_isolated(tid, &child)
                {
                    prop_assert_eq!(iso.spliced_exit(), iso.place_map()[&child.exit()]);
                    prop_assert!(!parent.net().has_place(iso.spliced_exit()));
                }
            }
        }
    }

    mod target_outputs {
        use super::*;

        proptest! {
            #[test]
            fn equals_parent_target_outputs(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(iso) = parent.splice_isolated(tid, &child)
                {
                    prop_assert_eq!(iso.target_outputs(), &[parent.exit()]);
                }
            }
        }
    }

    mod place_map {
        use super::*;

        proptest! {
            #[test]
            fn covers_every_child_place_disjoint_from_parent(
                p_base in 1u16..=500u16,
                c_base in 1u16..=500u16,
            ) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(iso) = parent.splice_isolated(tid, &child)
                {
                    prop_assert_eq!(iso.place_map().len(), child.net().places().len());
                    for &mapped in iso.place_map().values() {
                        prop_assert!(!parent.net().has_place(mapped));
                    }
                }
            }
        }
    }

    mod transition_map {
        use super::*;

        proptest! {
            #[test]
            fn covers_every_child_transition_disjoint_from_parent(
                p_base in 1u16..=500u16,
                c_base in 1u16..=500u16,
            ) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(iso) = parent.splice_isolated(tid, &child)
                {
                    prop_assert_eq!(
                        iso.transition_map().len(),
                        child.net().transitions().len()
                    );
                    for &mapped in iso.transition_map().values() {
                        prop_assert!(parent.net().transition(mapped).is_none());
                    }
                }
            }
        }
    }

    mod into_parts {
        use super::*;

        proptest! {
            #[test]
            fn preserves_all_four_fields(p_base in 1u16..=500u16, c_base in 1u16..=500u16) {
                if let (Some(parent), Some(child)) = (
                    simple_wf(p_base, p_base + 1, p_base, 1),
                    simple_wf(c_base, c_base + 1, c_base, 2),
                ) && let Some(tid) = t(p_base)
                    && let Ok(iso) = parent.splice_isolated(tid, &child)
                {
                    let expected = (
                        iso.workflow().clone(),
                        iso.target_outputs().to_vec(),
                        iso.place_map().clone(),
                        iso.transition_map().clone(),
                    );
                    prop_assert_eq!(iso.into_parts(), expected);
                }
            }
        }
    }
}

mod workflow_net {
    use super::*;

    fn multi_target_unit_fanout_case() -> impl Strategy<Value = (usize, usize)> {
        prop_oneof![
            Just((2usize, 32usize)),
            Just((5usize, 13usize)),
            Just((2usize, 33usize)),
            (2usize..=8usize, 1usize..=34usize),
        ]
    }

    mod splice {
        use super::*;

        proptest! {
            #[test]
            fn enforces_output_arity_product_across_exit_multiplicities(
                parent_exit_reps in 1usize..=8usize,
                child_exit_reps in 1usize..=16usize,
            ) {
                if let (Some(p1), Some(p2), Some(t1)) = (p(1), p(2), t(1))
                    && let Ok(pt) = Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        vec![p2; parent_exit_reps],
                        1u8,
                    )
                    && let Ok(pnet) = PetriNet::try_new(vec![p1, p2], vec![pt])
                    && let Ok(pwf) = WorkflowNet::try_new(pnet, p1, p2, Vec::new())
                    && let Ok(ct) = Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        vec![p2; child_exit_reps],
                        2u8,
                    )
                    && let Ok(cnet) = PetriNet::try_new(vec![p1, p2], vec![ct])
                    && let Ok(cwf) = WorkflowNet::try_new(cnet, p1, p2, Vec::new())
                {
                    let product = parent_exit_reps * child_exit_reps;
                    let res = pwf.splice(t1, &cwf);
                    prop_assert_eq!(res.is_ok(), product <= MAX_OUTPUT_PLACES);
                }
            }
        }
    }

    mod splice_with_reservation {
        use super::*;

        proptest! {
            #[test]
            fn enforces_transitive_fanout_product_across_all_bounded_fanouts(
                fanout_raw in 1u8..=64u8,
                child_exit_reps in 1usize..=8usize,
            ) {
                let nz = NonZeroU8::new(fanout_raw);
                let parent = simple_wf(1, 2, 1, 1);
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                let fanout = nz.and_then(|raw| ExitOutputFanout::try_new(raw).ok());
                let cwf = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, None)],
                    vec![p2; child_exit_reps],
                    2u8,
                )
                .ok()
                .and_then(|ct| PetriNet::try_new(vec![p1, p2], vec![ct]).ok())
                .and_then(|cnet| WorkflowNet::try_new(cnet, p1, p2, Vec::new()).ok());
                prop_assert!(parent.is_some());
                prop_assert!(fanout.is_some());
                prop_assert!(cwf.is_some());
                if let (Some(parent), Some(fanout), Some(cwf)) = (parent, fanout, cwf) {
                    let reservation =
                        SpliceReservation::empty().with_exit_output_fanout(fanout);
                    let product = usize::from(fanout_raw) * child_exit_reps;
                    let res = parent.splice_with_reservation(t1, &cwf, &reservation);
                    prop_assert_eq!(res.is_ok(), product <= MAX_OUTPUT_PLACES);
                }
            }

            #[test]
            fn rewrite_child_outputs_enforces_physical_output_bound(
                target_reps in 2usize..=8usize,
                exit_reps in 1usize..=16usize,
                non_exit_reps in 0usize..=4usize,
            ) {
                let c_mid = PlaceId::const_new::<1>();
                let c_exit = PlaceId::const_new::<2>();
                let mapped_mid = PlaceId::const_new::<10>();
                let p_exit = PlaceId::const_new::<20>();
                let t1 = TransitionId::const_new::<1>();
                let mut child_outputs = vec![c_mid; non_exit_reps];
                child_outputs.extend(core::iter::repeat_n(c_exit, exit_reps));
                let target_outputs = vec![p_exit; target_reps];
                let mut place_map: PlaceMap = BTreeMap::new();
                let _ = place_map.insert(c_mid, mapped_mid);
                let total = non_exit_reps + exit_reps * target_reps;
                let res = rewrite_child_outputs(
                    &child_outputs,
                    c_exit,
                    &target_outputs,
                    &place_map,
                    t1,
                );
                if total > MAX_OUTPUT_PLACES {
                    prop_assert_eq!(
                        res,
                        Err(SpliceError::OutputPortLimitExceeded {
                            transition: t1,
                            count: total,
                            max: MAX_OUTPUT_PLACES,
                        })
                    );
                } else {
                    let mut expected = vec![mapped_mid; non_exit_reps];
                    expected.extend(core::iter::repeat_n(p_exit, exit_reps * target_reps));
                    prop_assert_eq!(res.map(|outputs| outputs.as_slice().to_vec()), Ok(expected));
                }
            }

            #[test]
            fn enforces_exhaustion_unknown_target_budgets_and_terminals(
                scenario in 0u8..=7u8,
                extra in 0usize..=3usize,
                use_bad_child in any::<bool>(),
                fanout_raw in 2u8..=64u8,
            ) {
                let fixtures = simple_wf(1, 2, 1, 1)
                    .zip(simple_wf(1, 2, 1, 2))
                    .zip(two_writer_child_wf())
                    .zip(terminal_parent_wf())
                    .zip(child_with_mid_and_terminal());
                prop_assert!(fixtures.is_some());
                if let Some(((((parent, child), bad_child), term_parent), mid_child)) = fixtures
                {
                    let t1 = TransitionId::const_new::<1>();
                    let t2 = TransitionId::const_new::<2>();
                    match scenario {
                        0 => {
                            let missing = TransitionId::const_new::<99>();
                            prop_assert_eq!(
                                parent.splice_with_reservation(
                                    missing,
                                    &child,
                                    &SpliceReservation::empty(),
                                ),
                                Err(SpliceError::UnknownTargetTransition(missing))
                            );
                        }
                        1 => {
                            let extra_places = (MAX_PLACES - 4) + extra;
                            let total = 2 + extra_places + 1;
                            let res = parent.splice_with_reservation(
                                t1,
                                &child,
                                &SpliceReservation::empty()
                                    .with_extra_logical_places(extra_places),
                            );
                            prop_assert_eq!(res.is_ok(), total <= MAX_PLACES);
                        }
                        2 => {
                            let extra_trs = (MAX_TRANSITIONS - 3) + extra;
                            let total = 1 + extra_trs + 1;
                            let res = parent.splice_with_reservation(
                                t1,
                                &child,
                                &SpliceReservation::empty().with_extra_transitions(extra_trs),
                            );
                            prop_assert_eq!(res.is_ok(), total <= MAX_TRANSITIONS);
                        }
                        3 => {
                            let chosen = if use_bad_child { &bad_child } else { &mid_child };
                            let res = term_parent.splice_with_reservation(
                                t2,
                                chosen,
                                &SpliceReservation::empty(),
                            );
                            prop_assert_eq!(res.is_ok(), !use_bad_child);
                        }
                        4 => {
                            let ancestor = [PlaceId::const_new::<77>()];
                            let chosen = if use_bad_child { &bad_child } else { &child };
                            let res = parent.splice_with_reservation(
                                t1,
                                chosen,
                                &SpliceReservation::empty()
                                    .with_extra_terminal_targets(&ancestor),
                            );
                            prop_assert_eq!(res.is_ok(), !use_bad_child);
                        }
                        5 => {
                            let all_p: Vec<PlaceId> = (1u16..=4096).filter_map(p).collect();
                            prop_assert_eq!(
                                parent.splice_with_reservation(
                                    t1,
                                    &child,
                                    &SpliceReservation::empty().with_reserved_places(&all_p),
                                ),
                                Err(SpliceError::PlaceLimitExceeded {
                                    total: 4097,
                                    max: MAX_PLACES,
                                })
                            );
                        }
                        6 => {
                            let all_t: Vec<TransitionId> =
                                (1u16..=4096).filter_map(t).collect();
                            prop_assert_eq!(
                                parent.splice_with_reservation(
                                    t1,
                                    &child,
                                    &SpliceReservation::empty()
                                        .with_reserved_transitions(&all_t),
                                ),
                                Err(SpliceError::TransitionLimitExceeded {
                                    total: 4097,
                                    max: MAX_TRANSITIONS,
                                })
                            );
                        }
                        _ => {
                            let res_p = [PlaceId::const_new::<3>()];
                            let res_t = [TransitionId::const_new::<2>()];
                            let fanout = NonZeroU8::new(fanout_raw)
                                .and_then(|nz| ExitOutputFanout::try_new(nz).ok());
                            let p1 = PlaceId::const_new::<1>();
                            let p2 = PlaceId::const_new::<2>();
                            let double_child = Transition::try_atomic(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2, p2],
                                2u8,
                            )
                            .ok()
                            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                            .and_then(|net| {
                                WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
                            });
                            prop_assert!(fanout.is_some());
                            prop_assert!(double_child.is_some());
                            if let (Some(fanout), Some(double_child)) = (fanout, double_child) {
                                let reservation = SpliceReservation::empty()
                                    .with_reserved_places(&res_p)
                                    .with_reserved_transitions(&res_t)
                                    .with_exit_output_fanout(fanout);
                                let res = parent.splice_with_reservation(
                                    t1,
                                    &double_child,
                                    &reservation,
                                );
                                let within_bound =
                                    usize::from(fanout_raw) * 2 <= MAX_OUTPUT_PLACES;
                                prop_assert_eq!(res.is_ok(), within_bound);
                                if let Ok(spliced) = res {
                                    prop_assert_ne!(
                                        spliced.spliced_entry(),
                                        PlaceId::const_new::<3>()
                                    );
                                    prop_assert_ne!(
                                        spliced.transition_map()[&t1],
                                        TransitionId::const_new::<2>()
                                    );
                                }
                            }
                        }
                    }
                }
            }

            #[test]
            fn enforces_multi_target_unit_fanout_physical_output_bound(
                (target_reps, child_exit_reps) in multi_target_unit_fanout_case(),
                use_exit_place in any::<bool>(),
            ) {
                let parent = if use_exit_place {
                    multi_exit_child_wf(target_reps)
                } else {
                    multi_mid_target_parent_wf(target_reps)
                };
                let fixtures = parent.zip(multi_exit_child_wf(child_exit_reps));
                prop_assert!(fixtures.is_some());
                if let Some((parent, child)) = fixtures {
                    let t1 = TransitionId::const_new::<1>();
                    let product = target_reps * child_exit_reps;
                    let res =
                        parent.splice_with_reservation(t1, &child, &SpliceReservation::empty());
                    if product > MAX_OUTPUT_PLACES {
                        prop_assert_eq!(
                            res,
                            Err(SpliceError::OutputPortLimitExceeded {
                                transition: t1,
                                count: product,
                                max: MAX_OUTPUT_PLACES,
                            })
                        );
                    } else {
                        prop_assert!(res.is_ok());
                        if let Ok(spliced) = res {
                            let output_len = spliced
                                .transition_map()
                                .get(&t1)
                                .copied()
                                .and_then(|id| spliced.workflow().net().transition(id))
                                .map(|tr| tr.outputs().len());
                            prop_assert_eq!(output_len, Some(product));
                        }
                    }
                }
            }
        }
    }

    mod splice_isolated {
        use super::*;

        proptest! {
            #[test]
            fn accepts_single_writer_and_rejects_multi_writer_on_terminal_target(
                extra_writer in any::<bool>(),
            ) {
                if let (Some(parent), Some(p1), Some(p2), Some(t1), Some(t2), Some(g1), Some(g2)) =
                    (terminal_parent_wf(), p(1), p(2), t(1), t(2), g(1), g(2))
                {
                    let mut trs = Vec::new();
                    if let Ok(tr1) = Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, Some(g1))],
                        vec![p2],
                        10u8,
                    ) {
                        trs.push(tr1);
                    }
                    if extra_writer
                        && let Ok(tr2) = Transition::try_atomic(
                            t2,
                            vec![InputPort::dependency(p1, Some(g2))],
                            vec![p2],
                            11u8,
                        )
                    {
                        trs.push(tr2);
                    }
                    if let Ok(cnet) = PetriNet::try_new(vec![p1, p2], trs)
                        && let Ok(cwf) = WorkflowNet::try_new(cnet, p1, p2, Vec::new())
                    {
                        let res = parent.splice_isolated(t2, &cwf);
                        prop_assert_eq!(res.is_ok(), !extra_writer);
                    }
                }
            }
        }
    }

    mod splice_isolated_with_reservation {
        use super::*;

        proptest! {
            #[test]
            fn rejects_invalid_explicit_target_output_counts_and_places(
                term_reps in 0usize..=4usize,
                include_entry in any::<bool>(),
                include_unknown in any::<bool>(),
            ) {
                let fixtures = terminal_parent_wf().zip(simple_wf(1, 2, 1, 9));
                prop_assert!(fixtures.is_some());
                if let Some((parent, child)) = fixtures {
                    let t2 = TransitionId::const_new::<2>();
                    let p1 = PlaceId::const_new::<1>();
                    let p3 = PlaceId::const_new::<3>();
                    let p99 = PlaceId::const_new::<99>();
                    let mut outs = vec![p3; term_reps];
                    if include_entry {
                        outs.push(p1);
                    }
                    if include_unknown {
                        outs.push(p99);
                    }
                    let res = parent.splice_isolated_with_reservation(
                        t2,
                        &child,
                        &outs,
                        &SpliceReservation::empty(),
                    );
                    let expected_ok = term_reps == 1 && !include_entry && !include_unknown;
                    prop_assert_eq!(res.is_ok(), expected_ok);
                }
            }

            #[test]
            fn enforces_unknown_target_exhaustion_budgets_and_fanout(
                scenario in 0u8..=6u8,
                extra in 0usize..=3usize,
                use_bad_child in any::<bool>(),
                fanout_raw in 1u8..=64u8,
                child_exit_reps in 1usize..=8usize,
            ) {
                let fixtures = simple_wf(1, 2, 1, 1)
                    .zip(simple_wf(1, 2, 1, 2))
                    .zip(two_writer_child_wf())
                    .zip(child_with_mid_and_terminal())
                    .zip(multi_exit_child_wf(child_exit_reps));
                prop_assert!(fixtures.is_some());
                if let Some(((((parent, child), bad_child), mid_child), multi_child)) = fixtures
                {
                    let t1 = TransitionId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    match scenario {
                        0 => {
                            let missing = TransitionId::const_new::<99>();
                            prop_assert_eq!(
                                parent.splice_isolated_with_reservation(
                                    missing,
                                    &child,
                                    &[p2],
                                    &SpliceReservation::empty(),
                                ),
                                Err(SpliceError::UnknownTargetTransition(missing))
                            );
                        }
                        1 => {
                            let extra_places = (MAX_PLACES - 4) + extra;
                            let total = 2 + extra_places + 1;
                            let res = parent.splice_isolated_with_reservation(
                                t1,
                                &child,
                                &[p2],
                                &SpliceReservation::empty()
                                    .with_extra_logical_places(extra_places),
                            );
                            prop_assert_eq!(res.is_ok(), total <= MAX_PLACES);
                        }
                        2 => {
                            let extra_trs = (MAX_TRANSITIONS - 3) + extra;
                            let total = 1 + extra_trs + 1;
                            let res = parent.splice_isolated_with_reservation(
                                t1,
                                &child,
                                &[p2],
                                &SpliceReservation::empty().with_extra_transitions(extra_trs),
                            );
                            prop_assert_eq!(res.is_ok(), total <= MAX_TRANSITIONS);
                        }
                        3 => {
                            let ancestor = [PlaceId::const_new::<77>()];
                            let chosen = if use_bad_child { &bad_child } else { &mid_child };
                            let res = parent.splice_isolated_with_reservation(
                                t1,
                                chosen,
                                &[p2],
                                &SpliceReservation::empty()
                                    .with_extra_terminal_targets(&ancestor),
                            );
                            prop_assert_eq!(res.is_ok(), !use_bad_child);
                        }
                        4 => {
                            let all_p: Vec<PlaceId> = (1u16..=4096).filter_map(p).collect();
                            prop_assert_eq!(
                                parent.splice_isolated_with_reservation(
                                    t1,
                                    &child,
                                    &[p2],
                                    &SpliceReservation::empty().with_reserved_places(&all_p),
                                ),
                                Err(SpliceError::PlaceLimitExceeded {
                                    total: 4098,
                                    max: MAX_PLACES,
                                })
                            );
                        }
                        5 => {
                            let all_t: Vec<TransitionId> =
                                (1u16..=4096).filter_map(t).collect();
                            prop_assert_eq!(
                                parent.splice_isolated_with_reservation(
                                    t1,
                                    &child,
                                    &[p2],
                                    &SpliceReservation::empty()
                                        .with_reserved_transitions(&all_t),
                                ),
                                Err(SpliceError::TransitionLimitExceeded {
                                    total: 4097,
                                    max: MAX_TRANSITIONS,
                                })
                            );
                        }
                        _ => {
                            let res_p = [PlaceId::const_new::<3>()];
                            let res_t = [TransitionId::const_new::<2>()];
                            let fanout = NonZeroU8::new(fanout_raw)
                                .and_then(|nz| ExitOutputFanout::try_new(nz).ok());
                            prop_assert!(fanout.is_some());
                            if let Some(fanout) = fanout {
                                let reservation = SpliceReservation::empty()
                                    .with_reserved_places(&res_p)
                                    .with_reserved_transitions(&res_t)
                                    .with_exit_output_fanout(fanout);
                                let product = usize::from(fanout_raw) * child_exit_reps;
                                let res = parent.splice_isolated_with_reservation(
                                    t1,
                                    &multi_child,
                                    &[p2],
                                    &reservation,
                                );
                                prop_assert_eq!(res.is_ok(), product <= MAX_OUTPUT_PLACES);
                                if let Ok(iso) = res {
                                    prop_assert!(
                                        !iso.workflow()
                                            .net()
                                            .has_place(PlaceId::const_new::<3>())
                                    );
                                    prop_assert!(
                                        iso.workflow()
                                            .net()
                                            .transition(TransitionId::const_new::<2>())
                                            .is_none()
                                    );
                                }
                            }
                        }
                    }
                }
            }

            #[test]
            fn enforces_multi_target_unit_fanout_physical_output_bound(
                (target_reps, child_exit_reps) in multi_target_unit_fanout_case(),
                use_exit_place in any::<bool>(),
            ) {
                let fixtures =
                    multi_mid_target_parent_wf(1).zip(multi_exit_child_wf(child_exit_reps));
                prop_assert!(fixtures.is_some());
                if let Some((parent, child)) = fixtures {
                    let t1 = TransitionId::const_new::<1>();
                    let target_place = if use_exit_place {
                        PlaceId::const_new::<3>()
                    } else {
                        PlaceId::const_new::<2>()
                    };
                    let target_outputs = vec![target_place; target_reps];
                    let product = target_reps * child_exit_reps;
                    let res = parent.splice_isolated_with_reservation(
                        t1,
                        &child,
                        &target_outputs,
                        &SpliceReservation::empty(),
                    );
                    if product > MAX_OUTPUT_PLACES {
                        prop_assert_eq!(
                            res,
                            Err(SpliceError::OutputPortLimitExceeded {
                                transition: t1,
                                count: product,
                                max: MAX_OUTPUT_PLACES,
                            })
                        );
                    } else {
                        prop_assert!(res.is_ok());
                        if let Ok(iso) = res {
                            prop_assert_eq!(iso.target_outputs(), target_outputs.as_slice());
                        }
                    }
                }
            }
        }
    }
}
