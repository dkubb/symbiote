use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroU8;

use proptest::prelude::*;

use super::tests::{
    chain_wf, child_with_mid_and_terminal, g, multi_exit_child_wf, multi_mid_target_parent_wf, p,
    parallel_wf, simple_wf, t, terminal_parent_wf, two_writer_child_wf,
};
use super::{SpliceError, SpliceReservation};
use crate::id::{ExitOutputFanout, GuardTag, PlaceId, TransitionId};
use crate::net::{MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet, Transition};
use crate::port::InputPort;
use crate::workflow::WorkflowNet;

/// Sibling size that leaves the two-place parent and child one unit below a limit of 1024.
const EDGE_LEN: u16 = 1021;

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
            }
        }
    }

    mod for_siblings {
        use alloc::collections::{BTreeMap, BTreeSet};

        use super::*;

        fn build_sparse_chain_wf(
            place_ids: &[u16],
            tr_ids: &[u16],
        ) -> Option<WorkflowNet<u8, GuardTag>> {
            if place_ids.len() < 2 || tr_ids.len() + 1 != place_ids.len() {
                return None;
            }
            let places: Vec<PlaceId> = place_ids.iter().copied().map(p).collect::<Option<_>>()?;
            let mut transitions = Vec::with_capacity(tr_ids.len());
            for (idx, &raw_tid) in tr_ids.iter().enumerate() {
                let tid = t(raw_tid)?;
                transitions.push(
                    Transition::try_atomic(
                        tid,
                        vec![InputPort::dependency(places[idx], None)],
                        vec![places[idx + 1]],
                        1u8,
                    )
                    .ok()?,
                );
            }
            let net = PetriNet::try_new(places.clone(), transitions).ok()?;
            WorkflowNet::try_new(net, places[0], *places.last()?, Vec::new()).ok()
        }

        fn build_parallel_wf(
            entry_raw: u16,
            exit_raw: u16,
            first_tr: u16,
            count: u16,
        ) -> Option<WorkflowNet<u8, GuardTag>> {
            let entry = p(entry_raw)?;
            let exit = p(exit_raw)?;
            let mut transitions = Vec::with_capacity(usize::from(count));
            for idx in 0..count {
                let tid = t(first_tr + idx)?;
                let guard = g(idx + 1)?;
                transitions.push(
                    Transition::try_atomic(
                        tid,
                        vec![InputPort::dependency(entry, Some(guard))],
                        vec![exit],
                        1u8,
                    )
                    .ok()?,
                );
            }
            let net = PetriNet::try_new(vec![entry, exit], transitions).ok()?;
            WorkflowNet::try_new(net, entry, exit, Vec::new()).ok()
        }

        fn expected_lowest_free_maps(
            owner: &WorkflowNet<u8, GuardTag>,
            siblings: &[WorkflowNet<u8, GuardTag>],
            child: &WorkflowNet<u8, GuardTag>,
            isolated: bool,
        ) -> (BTreeMap<PlaceId, PlaceId>, BTreeMap<TransitionId, TransitionId>) {
            let mut used_places: BTreeSet<u16> =
                owner.net().places().iter().map(|id| id.as_u16()).collect();
            let mut used_trs: BTreeSet<u16> =
                owner.net().transitions().iter().map(|tr| tr.id().as_u16()).collect();
            for sib in siblings {
                used_places.extend(sib.net().places().iter().map(|id| id.as_u16()));
                used_trs.extend(sib.net().transitions().iter().map(|tr| tr.id().as_u16()));
            }
            let expected_child_places: Vec<PlaceId> = if isolated {
                child.net().places().to_vec()
            } else {
                child.net().places().iter().copied().filter(|&pl| pl != child.exit()).collect()
            };
            let expected_fresh_p: Vec<PlaceId> = (1u16..=4096)
                .filter(|id| !used_places.contains(id))
                .take(expected_child_places.len())
                .filter_map(p)
                .collect();
            let expected_place_map: BTreeMap<PlaceId, PlaceId> =
                expected_child_places.into_iter().zip(expected_fresh_p).collect();

            let expected_child_trs: Vec<TransitionId> =
                child.net().transitions().iter().map(Transition::id).collect();
            let expected_fresh_t: Vec<TransitionId> = (1u16..=4096)
                .filter(|id| !used_trs.contains(id))
                .take(expected_child_trs.len())
                .filter_map(t)
                .collect();
            let expected_tr_map: BTreeMap<TransitionId, TransitionId> =
                expected_child_trs.into_iter().zip(expected_fresh_t).collect();
            (expected_place_map, expected_tr_map)
        }

        fn build_permuted_chain_wf(
            interior_count: usize,
            reverse_interior: bool,
        ) -> Option<WorkflowNet<u8, GuardTag>> {
            let mut ordered = Vec::with_capacity(interior_count + 2);
            ordered.push(p(100)?);
            for idx in 0..interior_count {
                let raw = 110 + u16::try_from(idx).ok()? * 3;
                ordered.push(p(raw)?);
            }
            ordered.push(p(200)?);
            let mut transitions = Vec::with_capacity(interior_count + 1);
            for idx in 0..=interior_count {
                let tid = t(50 + u16::try_from(idx).ok()?)?;
                transitions.push(
                    Transition::try_atomic(
                        tid,
                        vec![InputPort::dependency(ordered[idx], None)],
                        vec![ordered[idx + 1]],
                        2u8,
                    )
                    .ok()?,
                );
            }
            // Declare places in permuted (non-ascending) order so allocation order is
            // distinguished from sorted PlaceId order.
            let mut declared = ordered.clone();
            if reverse_interior && interior_count >= 2 {
                declared[1..=interior_count].reverse();
            }
            let net = PetriNet::try_new(declared, transitions).ok()?;
            WorkflowNet::try_new(net, ordered[0], *ordered.last()?, Vec::new()).ok()
        }

        proptest! {
            #[test]
            fn reserves_exact_lowest_free_ids_in_child_order_across_multi_sibling_shapes(
                sibling_specs in prop::collection::vec((0usize..=3usize, 0u16..=4u16), 0..=5),
                child_interior in 1usize..=5usize,
                reverse_interior in any::<bool>(),
                isolated in any::<bool>(),
            ) {
                // Owner uses low places [1, 2] and transition [1]. Every sibling `s` claims
                // interleaved low IDs right above the owner so all 0..=5 siblings shift the
                // child's lowest free IDs!
                let owner = simple_wf(1, 2, 1, 1);
                let child = build_permuted_chain_wf(child_interior, reverse_interior);
                prop_assert!(owner.is_some() && child.is_some());
                if let (Some(owner), Some(child)) = (owner, child) {
                    let sib_count = sibling_specs.len();
                    let Ok(sib_count_u16) = u16::try_from(sib_count) else {
                        prop_assert!(false, "sibling count must fit in u16");
                        return Ok(());
                    };
                    let mut siblings = Vec::with_capacity(sib_count);
                    let mut next_extra_p = 3 + sib_count_u16 * 2 + 2;
                    let mut next_extra_t = 2 + sib_count_u16 + 2;
                    for (s, (interior_len, gap)) in sibling_specs.into_iter().enumerate() {
                        let Ok(s_u16) = u16::try_from(s) else {
                            prop_assert!(false, "sibling index must fit in u16");
                            return Ok(());
                        };
                        let mut p_ids = Vec::with_capacity(2 + interior_len);
                        p_ids.push(3 + s_u16);
                        for _ in 0..interior_len {
                            next_extra_p += 1 + gap;
                            p_ids.push(next_extra_p);
                        }
                        p_ids.push(3 + sib_count_u16 + s_u16);

                        let mut t_ids = Vec::with_capacity(1 + interior_len);
                        t_ids.push(2 + s_u16);
                        for _ in 0..interior_len {
                            next_extra_t += 1 + gap;
                            t_ids.push(next_extra_t);
                        }
                        let sib = build_sparse_chain_wf(&p_ids, &t_ids);
                        prop_assert!(sib.is_some());
                        if let Some(sib) = sib {
                            siblings.push(sib);
                        }
                    }

                    let (expected_place_map, expected_tr_map) =
                        expected_lowest_free_maps(&owner, &siblings, &child, isolated);
                    let reservation = SpliceReservation::for_siblings(siblings.iter());
                    let target = TransitionId::const_new::<1>();
                    if isolated {
                        let res = owner.splice_isolated_with_reservation(
                            target,
                            &child,
                            &[owner.exit()],
                            &reservation,
                        );
                        prop_assert!(res.is_ok());
                        if let Ok(iso) = res {
                            prop_assert_eq!(iso.place_map(), &expected_place_map);
                            prop_assert_eq!(iso.transition_map(), &expected_tr_map);
                        }
                    } else {
                        let res = owner.splice_with_reservation(target, &child, &reservation);
                        prop_assert!(res.is_ok());
                        if let Ok(spliced) = res {
                            prop_assert_eq!(spliced.place_map(), &expected_place_map);
                            prop_assert_eq!(spliced.transition_map(), &expected_tr_map);
                        }
                    }
                }
            }

            #[test]
            fn enforces_exact_place_and_transition_occupancy_bounds_across_multiple_siblings(
                sibling_count in 1usize..=5usize,
                isolated in any::<bool>(),
                overflow_places in any::<bool>(),
            ) {
                // Build `sibling_count` siblings whose combined logical place count or transition
                // count reaches exact MAX and MAX+1.
                let owner = simple_wf(1, 2, 1, 1);
                let target = TransitionId::const_new::<1>();
                prop_assert!(owner.is_some());
                if let Some(owner) = owner {
                    if overflow_places {
                        // Owner has 2 places. Partition 1020 logical places across `sibling_count`
                        // siblings (so owner + siblings = 1022), then test child with 2 vs 3 non-exit places.
                        let total_sib_logical = MAX_PLACES - 4;
                        let base_logical = total_sib_logical / sibling_count;
                        let rem = total_sib_logical % sibling_count;
                        let mut siblings = Vec::with_capacity(sibling_count);
                        let mut next_p = 3u16;
                        let mut next_t = 2u16;
                        for idx in 0..sibling_count {
                            let logical = base_logical + usize::from(idx < rem);
                            let (Ok(place_count), Ok(logical_u16)) =
                                (u16::try_from(logical + 1), u16::try_from(logical))
                            else {
                                prop_assert!(false, "sibling place counts must fit in u16");
                                return Ok(());
                            };
                            let sib = chain_wf(next_p, place_count, next_t);
                            prop_assert!(sib.is_some());
                            if let Some(sib) = sib {
                                siblings.push(sib);
                            }
                            next_p += place_count;
                            next_t += logical_u16;
                        }
                        let reservation = SpliceReservation::for_siblings(siblings.iter());
                        let fit_child = chain_wf(1, 3, 1);
                        let over_child = chain_wf(1, 4, 1);
                        prop_assert!(fit_child.is_some() && over_child.is_some());
                        if let (Some(fit_child), Some(over_child)) = (fit_child, over_child) {
                            let (exp_pm, exp_tm) =
                                expected_lowest_free_maps(&owner, &siblings, &fit_child, isolated);
                            if isolated {
                                let ok_res = owner.splice_isolated_with_reservation(
                                    target,
                                    &fit_child,
                                    &[owner.exit()],
                                    &reservation,
                                );
                                prop_assert!(ok_res.is_ok());
                                if let Ok(iso) = ok_res {
                                    prop_assert_eq!(iso.place_map(), &exp_pm);
                                    prop_assert_eq!(iso.transition_map(), &exp_tm);
                                }
                                prop_assert_eq!(
                                    owner.splice_isolated_with_reservation(
                                        target,
                                        &over_child,
                                        &[owner.exit()],
                                        &reservation,
                                    ),
                                    Err(SpliceError::PlaceLimitExceeded {
                                        total: MAX_PLACES + 1,
                                        max: MAX_PLACES,
                                    })
                                );
                            } else {
                                let ok_res =
                                    owner.splice_with_reservation(target, &fit_child, &reservation);
                                prop_assert!(ok_res.is_ok());
                                if let Ok(spliced) = ok_res {
                                    prop_assert_eq!(spliced.place_map(), &exp_pm);
                                    prop_assert_eq!(spliced.transition_map(), &exp_tm);
                                }
                                prop_assert_eq!(
                                    owner.splice_with_reservation(
                                        target,
                                        &over_child,
                                        &reservation,
                                    ),
                                    Err(SpliceError::PlaceLimitExceeded {
                                        total: MAX_PLACES + 1,
                                        max: MAX_PLACES,
                                    })
                                );
                            }
                        }
                    } else {
                        // Owner has 1 transition + 2 places. Use parallel transitions on each sibling
                        // (2 places, many transitions) so transition budget hits MAX_TRANSITIONS before places.
                        let total_sib_trs = MAX_TRANSITIONS - 2;
                        let base_trs = total_sib_trs / sibling_count;
                        let rem = total_sib_trs % sibling_count;
                        let mut siblings = Vec::with_capacity(sibling_count);
                        let mut next_p = 3u16;
                        let mut next_t = 2u16;
                        for idx in 0..sibling_count {
                            let Ok(tr_count) = u16::try_from(base_trs + usize::from(idx < rem))
                            else {
                                prop_assert!(false, "sibling transition count must fit in u16");
                                return Ok(());
                            };
                            let sib = build_parallel_wf(next_p, next_p + 1, next_t, tr_count);
                            prop_assert!(sib.is_some());
                            if let Some(sib) = sib {
                                siblings.push(sib);
                            }
                            next_p += 2;
                            next_t += tr_count;
                        }
                        let reservation = SpliceReservation::for_siblings(siblings.iter());
                        let fit_child = simple_wf(1, 2, 1, 2);
                        let over_child = parallel_wf(2);
                        prop_assert!(fit_child.is_some() && over_child.is_some());
                        if let (Some(fit_child), Some(over_child)) = (fit_child, over_child) {
                            let (exp_pm, exp_tm) =
                                expected_lowest_free_maps(&owner, &siblings, &fit_child, isolated);
                            if isolated {
                                let ok_res = owner.splice_isolated_with_reservation(
                                    target,
                                    &fit_child,
                                    &[owner.exit()],
                                    &reservation,
                                );
                                prop_assert!(ok_res.is_ok());
                                if let Ok(iso) = ok_res {
                                    prop_assert_eq!(iso.place_map(), &exp_pm);
                                    prop_assert_eq!(iso.transition_map(), &exp_tm);
                                }
                                prop_assert_eq!(
                                    owner.splice_isolated_with_reservation(
                                        target,
                                        &over_child,
                                        &[owner.exit()],
                                        &reservation,
                                    ),
                                    Err(SpliceError::TransitionLimitExceeded {
                                        total: MAX_TRANSITIONS + 1,
                                        max: MAX_TRANSITIONS,
                                    })
                                );
                            } else {
                                let ok_res =
                                    owner.splice_with_reservation(target, &fit_child, &reservation);
                                prop_assert!(ok_res.is_ok());
                                if let Ok(spliced) = ok_res {
                                    prop_assert_eq!(spliced.place_map(), &exp_pm);
                                    prop_assert_eq!(spliced.transition_map(), &exp_tm);
                                }
                                prop_assert_eq!(
                                    owner.splice_with_reservation(
                                        target,
                                        &over_child,
                                        &reservation,
                                    ),
                                    Err(SpliceError::TransitionLimitExceeded {
                                        total: MAX_TRANSITIONS + 1,
                                        max: MAX_TRANSITIONS,
                                    })
                                );
                            }
                        }
                    }
                }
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
            fn mixed_exit_and_non_exit_outputs_preserve_exact_remapped_order_and_64_65_bound(
                p2_reps in 1usize..=6usize,
                exit_reps in 1usize..=16usize,
                non_exit_reps in 0usize..=4usize,
            ) {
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

                // Parent target transition writes distinct repeated targets `[p2, ..., p2, p4]`
                // (both `p2` and `p4` drain to `p3`) so reversing targets is caught.
                let mut target_outputs = vec![p2; p2_reps];
                target_outputs.push(p4);
                let target_reps = target_outputs.len();
                let parent = Transition::try_atomic(
                    t1,
                    vec![InputPort::<GuardTag>::dependency(p1, None)],
                    target_outputs.clone(),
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

                // Child transition writes interleaved non-exit (`p2`) and exit (`p3`) outputs.
                let mut child_outputs = Vec::with_capacity(non_exit_reps + exit_reps);
                let mut rem_non = non_exit_reps;
                let mut rem_exit = exit_reps;
                while rem_non > 0 || rem_exit > 0 {
                    if rem_non > 0 {
                        child_outputs.push(p2);
                        rem_non -= 1;
                    }
                    if rem_exit > 0 {
                        child_outputs.push(p3);
                        rem_exit -= 1;
                    }
                }
                let child = if non_exit_reps == 0 {
                    Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        child_outputs.clone(),
                        10u8,
                    )
                    .ok()
                    .and_then(|tr1| PetriNet::try_new(vec![p1, p3], vec![tr1]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok())
                } else {
                    Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        child_outputs.clone(),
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
                    .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok())
                };

                prop_assert!(parent.is_some() && child.is_some());
                if let (Some(parent), Some(child)) = (parent, child) {
                    let total = non_exit_reps + exit_reps * target_reps;
                    let res = parent.splice(t1, &child);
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
                        prop_assert!(res.is_ok());
                        if let Ok(spliced) = res {
                            // Independently derived lowest free IDs: parent uses places {1,2,3,4}
                            // and transitions {1,2,3}, so child non-exit [p1, p2] -> [5, 6] and t1 -> 4.
                            let expected_t1 = TransitionId::const_new::<4>();
                            let expected_p2 = PlaceId::const_new::<6>();
                            prop_assert_eq!(spliced.transition_map().get(&t1), Some(&expected_t1));
                            if non_exit_reps > 0 {
                                prop_assert_eq!(spliced.place_map().get(&p2), Some(&expected_p2));
                            } else {
                                prop_assert_eq!(spliced.place_map().get(&p2), None);
                            }
                            let mut expected = Vec::with_capacity(total);
                            for &out_p in &child_outputs {
                                if out_p == p3 {
                                    expected.extend_from_slice(&target_outputs);
                                } else {
                                    expected.push(expected_p2);
                                }
                            }
                            let actual_tr = spliced.workflow().net().transition(expected_t1);
                            prop_assert_eq!(
                                actual_tr.map(Transition::outputs),
                                Some(expected.as_slice())
                            );
                        }
                    }

                    // Unconditionally verify BOTH exact 64 and 65 physical output boundaries
                    // plus explicit isolated target-output validation failures.
                    let boundary_parent = Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        vec![p2; 8],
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
                    .and_then(|(tr1, tr2)| PetriNet::try_new(vec![p1, p2, p3], vec![tr1, tr2]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok());
                    let child_64 = Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        vec![p3; 8],
                        10u8,
                    )
                    .ok()
                    .and_then(|tr1| PetriNet::try_new(vec![p1, p3], vec![tr1]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok());
                    let mut out_65 = vec![p2];
                    out_65.extend(core::iter::repeat_n(p3, 8));
                    let child_65 = Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        out_65,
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

                    prop_assert!(
                        boundary_parent.is_some() && child_64.is_some() && child_65.is_some()
                    );
                    if let (Some(bp), Some(c64), Some(c65)) =
                        (boundary_parent, child_64, child_65)
                    {
                        let res_64 = bp.splice(t1, &c64);
                        prop_assert!(res_64.is_ok());
                        if let Ok(spliced) = res_64 {
                            let expected_mt1 = TransitionId::const_new::<3>();
                            let expected_max = vec![p2; MAX_OUTPUT_PLACES];
                            prop_assert_eq!(
                                spliced.workflow().net().transition(expected_mt1).map(Transition::outputs),
                                Some(expected_max.as_slice())
                            );
                        }
                        prop_assert_eq!(
                            bp.splice(t1, &c65),
                            Err(SpliceError::OutputPortLimitExceeded {
                                transition: t1,
                                count: MAX_OUTPUT_PLACES + 1,
                                max: MAX_OUTPUT_PLACES,
                            })
                        );
                    }
                }
            }


            #[test]
            fn enforces_unknown_target_budgets_and_terminals(
                scenario in 0u8..=5u8,
                extra in 0u16..=3u16,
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
                            let total = MAX_PLACES - 1 + usize::from(extra);
                            let wide = chain_wf(3, EDGE_LEN + extra, 2);
                            prop_assert!(wide.is_some());
                            let res = parent.splice_with_reservation(
                                t1,
                                &child,
                                &SpliceReservation::for_siblings(wide.as_ref()),
                            );
                            prop_assert_eq!(res.is_ok(), total <= MAX_PLACES);
                        }
                        2 => {
                            let total = MAX_TRANSITIONS - 1 + usize::from(extra);
                            let busy = parallel_wf(EDGE_LEN + extra);
                            prop_assert!(busy.is_some());
                            let res = parent.splice_with_reservation(
                                t1,
                                &child,
                                &SpliceReservation::for_siblings(busy.as_ref()),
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
                        _ => {
                            let sibling = simple_wf(3, 4, 2, 5);
                            prop_assert!(sibling.is_some());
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
                                let reservation = SpliceReservation::for_siblings(sibling.as_ref())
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
                unknown_first in any::<bool>(),
            ) {
                let fixtures = terminal_parent_wf().zip(simple_wf(1, 2, 1, 9));
                prop_assert!(fixtures.is_some());
                if let Some((parent, child)) = fixtures {
                    let t2 = TransitionId::const_new::<2>();
                    let p1 = PlaceId::const_new::<1>();
                    let p3 = PlaceId::const_new::<3>();
                    let p99 = PlaceId::const_new::<99>();
                    let mut outs = vec![p3; term_reps];
                    if unknown_first {
                        if include_unknown {
                            outs.push(p99);
                        }
                        if include_entry {
                            outs.push(p1);
                        }
                    } else {
                        if include_entry {
                            outs.push(p1);
                        }
                        if include_unknown {
                            outs.push(p99);
                        }
                    }
                    let res = parent.splice_isolated_with_reservation(
                        t2,
                        &child,
                        &outs,
                        &SpliceReservation::empty(),
                    );
                    if outs.is_empty() {
                        prop_assert_eq!(res, Err(SpliceError::EmptyTargetOutputs));
                    } else if include_unknown && (!include_entry || unknown_first) {
                        prop_assert_eq!(res, Err(SpliceError::UnknownTargetOutputPlace(p99)));
                    } else if include_entry {
                        prop_assert_eq!(res, Err(SpliceError::TargetOutputTargetsEntry(p1)));
                    } else if term_reps > 1 {
                        prop_assert_eq!(
                            res,
                            Err(SpliceError::TerminalInDegreeExceeded {
                                place: p3,
                                in_degree: term_reps,
                            })
                        );
                    } else {
                        prop_assert!(res.is_ok());
                        if let Ok(iso) = res {
                            prop_assert_eq!(iso.target_outputs(), &[p3]);
                        }
                    }
                }
            }

            #[test]
            fn enforces_unknown_target_budgets_and_fanout(
                scenario in 0u8..=4u8,
                extra in 0u16..=3u16,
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
                            let total = MAX_PLACES - 1 + usize::from(extra);
                            let wide = chain_wf(3, EDGE_LEN + extra, 2);
                            prop_assert!(wide.is_some());
                            let res = parent.splice_isolated_with_reservation(
                                t1,
                                &child,
                                &[p2],
                                &SpliceReservation::for_siblings(wide.as_ref()),
                            );
                            prop_assert_eq!(res.is_ok(), total <= MAX_PLACES);
                        }
                        2 => {
                            let total = MAX_TRANSITIONS - 1 + usize::from(extra);
                            let busy = parallel_wf(EDGE_LEN + extra);
                            prop_assert!(busy.is_some());
                            let res = parent.splice_isolated_with_reservation(
                                t1,
                                &child,
                                &[p2],
                                &SpliceReservation::for_siblings(busy.as_ref()),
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
                        _ => {
                            let sibling = simple_wf(3, 4, 2, 5);
                            prop_assert!(sibling.is_some());
                            let fanout = NonZeroU8::new(fanout_raw)
                                .and_then(|nz| ExitOutputFanout::try_new(nz).ok());
                            prop_assert!(fanout.is_some());
                            if let Some(fanout) = fanout {
                                let reservation = SpliceReservation::for_siblings(sibling.as_ref())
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

    mod splice_isolated_and_assembly_guards {
        use alloc::borrow::ToOwned;

        use super::*;

        proptest! {
            #[test]
            fn rejects_unknown_target_excess_outputs_and_colliding_remapped_endpoints(
                unknown_raw in 10u16..=64,
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = TransitionId::const_new::<1>();
                if let (Some(unknown_t), Ok(tr)) = (
                    TransitionId::try_from_u16(unknown_raw),
                    Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        vec![p2],
                        "step".to_owned(),
                    ),
                ) && let Ok(net) = PetriNet::try_new(vec![p1, p2], vec![tr])
                    && let Ok(wf) = WorkflowNet::try_new(net, p1, p2, Vec::new())
                {
                    prop_assert_eq!(
                        wf.splice_isolated(unknown_t, &wf),
                        Err(SpliceError::UnknownTargetTransition(unknown_t))
                    );
                    // Verify both `splice` and `splice_isolated` succeed on valid multi-transition / terminal shapes.
                    prop_assert!(wf.splice_isolated(t1, &wf).is_ok());
                    let p3 = PlaceId::const_new::<3>();
                    let p4 = PlaceId::const_new::<4>();
                    let t2 = TransitionId::const_new::<2>();
                    if let (Ok(pt1), Ok(pt2), Ok(ct1)) = (
                        Transition::try_atomic(
                            t1,
                            vec![InputPort::<GuardTag>::dependency(p1, None)],
                            vec![p2],
                            "p1".to_owned(),
                        ),
                        Transition::try_atomic(
                            t2,
                            vec![InputPort::<GuardTag>::dependency(p2, None)],
                            vec![p3],
                            "p2".to_owned(),
                        ),
                        Transition::try_atomic(
                            t1,
                            vec![InputPort::<GuardTag>::dependency(p1, None)],
                            vec![p2, p4],
                            "c1".to_owned(),
                        ),
                    ) && let (Ok(pnet), Ok(cnet)) = (
                        PetriNet::try_new(vec![p1, p2, p3], vec![pt1, pt2]),
                        PetriNet::try_new(vec![p1, p2, p4], vec![ct1]),
                    ) && let (Ok(parent_wf), Ok(child_wf)) = (
                        WorkflowNet::try_new(pnet, p1, p3, Vec::new()),
                        WorkflowNet::try_new(cnet, p1, p2, vec![p4]),
                    ) {
                        prop_assert!(parent_wf.splice(t1, &child_wf).is_ok());
                    }

                }
            }
        }
    }
}
