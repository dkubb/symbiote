use alloc::vec;

use proptest::prelude::*;

use super::FireError;
use crate::id::{GuardTag, PlaceId, TransitionId};
use crate::marking::Marking;
use crate::net::{PetriNet, Transition};
use crate::port::InputPort;
use crate::token::ColoredToken;
use crate::workflow::WorkflowNet;

proptest! {
    #[test]
    fn workflow_and_petri_fire_agree_with_enablement_and_enforce_all_preconditions(
        raw_tag in 1u16..=8,
        raw_other_tag in 1u16..=8,
        origin_a in 1u64..=100,
        origin_b in 1u64..=100,
    ) {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        let unknown_t = TransitionId::const_new::<99>();

        let guard_tag = GuardTag::try_from_u16(raw_tag);
        let alt_tag = GuardTag::try_from_u16(if raw_other_tag == raw_tag {
            if raw_tag == 8 { 1 } else { raw_tag + 1 }
        } else {
            raw_other_tag
        });
        prop_assert!(guard_tag.is_some());
        prop_assert!(alt_tag.is_some());
        if let (Some(guard_tag), Some(alt_tag)) = (guard_tag, alt_tag) {
            let tr = Transition::try_atomic(
                t1,
                vec![
                    InputPort::dependency(p1, Some(guard_tag)),
                    InputPort::control(p1, None),
                ],
                vec![p2],
                "step",
            );
            prop_assert!(tr.is_ok());
            if let Ok(tr) = tr
                && let Ok(net) = PetriNet::try_new(vec![p1, p2], vec![tr])
                && let Ok(wf) = WorkflowNet::try_new(net, p1, p2, vec![])
            {
                let tok_match = ColoredToken::new(origin_a, "a", guard_tag);
                let tok_mismatch = ColoredToken::new(origin_b, "b", alt_tag);
                let produced = ColoredToken::new(origin_a + 1, "out", guard_tag);

                let mut marking = Marking::empty();
                marking.push(p1, tok_match);
                marking.push(p1, tok_mismatch);

                let match_idx = marking
                    .tokens_at(p1)
                    .iter()
                    .position(|t| t == &tok_match);
                let mismatch_idx = marking
                    .tokens_at(p1)
                    .iter()
                    .position(|t| t == &tok_mismatch);
                if let (Some(m_idx), Some(mm_idx)) = (match_idx, mismatch_idx) {
                    // Valid selection: enabled on both WorkflowNet and PetriNet.
                    prop_assert!(wf.is_enabled(&marking, t1, &[m_idx, mm_idx]));
                    prop_assert!(wf.net().is_enabled(&marking, t1, &[m_idx, mm_idx]));

                    let wf_out = wf.fire(&marking, t1, &[m_idx, mm_idx], &produced);
                    let net_out = wf.net().fire(&marking, t1, &[m_idx, mm_idx], &produced);
                    prop_assert_eq!(&wf_out, &net_out);
                    prop_assert!(wf_out.is_ok());
                    if let Ok(outcome) = wf_out {
                        prop_assert_eq!(outcome.consumed(), &[tok_match, tok_mismatch]);
                        prop_assert_eq!(outcome.marking().tokens_at(p1), &[]);
                        prop_assert_eq!(outcome.marking().tokens_at(p2), &[produced]);
                        let expected_marking = outcome.marking().clone();
                        let expected_consumed = outcome.consumed().to_vec();
                        prop_assert_eq!(outcome.into_parts(), (expected_marking, expected_consumed));
                    }

                    // Unknown transition.
                    prop_assert!(!wf.is_enabled(&marking, unknown_t, &[m_idx, mm_idx]));
                    prop_assert_eq!(
                        wf.fire(&marking, unknown_t, &[m_idx, mm_idx], &produced),
                        Err(FireError::UnknownTransition(unknown_t))
                    );

                    // Arity mismatch.
                    prop_assert!(!wf.is_enabled(&marking, t1, &[m_idx]));
                    prop_assert_eq!(
                        wf.fire(&marking, t1, &[m_idx], &produced),
                        Err(FireError::InputArityMismatch { expected: 2, actual: 1 })
                    );

                    // Out-of-bounds token index.
                    prop_assert!(!wf.is_enabled(&marking, t1, &[m_idx, 9]));
                    prop_assert_eq!(
                        wf.fire(&marking, t1, &[m_idx, 9], &produced),
                        Err(FireError::TokenIndexOutOfBounds {
                            place: p1,
                            index: 9,
                            available: 2,
                        })
                    );

                    // Duplicate token slot selection.
                    prop_assert!(!wf.is_enabled(&marking, t1, &[m_idx, m_idx]));
                    prop_assert_eq!(
                        wf.fire(&marking, t1, &[m_idx, m_idx], &produced),
                        Err(FireError::DuplicateTokenSelection { place: p1, index: m_idx })
                    );

                    // Guard mismatch.
                    prop_assert!(!wf.is_enabled(&marking, t1, &[mm_idx, m_idx]));
                    prop_assert_eq!(
                        wf.fire(&marking, t1, &[mm_idx, m_idx], &produced),
                        Err(FireError::GuardMismatch { place: p1, port_index: 0 })
                    );
                }
            }
        }
    }
}
