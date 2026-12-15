use core::num::NonZeroU8;
use core::str::FromStr;

use proptest::prelude::*;
use verin::ClosedSet;

use super::{ExitOutputFanout, GuardTag, PlaceId, PortKind, TransitionId, WorkflowEndpoints};

#[test]
fn place_id_accepts_bounds_and_rejects_outside() {
    let min = PlaceId::const_new::<1>();
    let max = PlaceId::const_new::<4096>();
    assert_eq!(*min.as_inner(), 1);
    assert_eq!(PlaceId::try_new(1), Ok(min));
    assert_eq!(PlaceId::try_new(4096), Ok(max));
    assert_eq!(PlaceId::try_from(1u16), Ok(min));
    assert_eq!(PlaceId::from_str("1"), Ok(min));
    assert!(PlaceId::from_str("0").is_err());
    assert!(PlaceId::from_str("bad").is_err());
    assert_eq!(max.into_inner(), 4096);
    assert!(PlaceId::try_new(0).is_err());
    assert!(PlaceId::try_new(4097).is_err());
}

#[test]
fn transition_id_accepts_bounds_and_rejects_outside() {
    let min = TransitionId::const_new::<1>();
    let max = TransitionId::const_new::<4096>();
    assert_eq!(*min.as_inner(), 1);
    assert_eq!(TransitionId::try_new(1), Ok(min));
    assert_eq!(TransitionId::try_new(4096), Ok(max));
    assert_eq!(TransitionId::try_from(1u16), Ok(min));
    assert_eq!(TransitionId::from_str("1"), Ok(min));
    assert!(TransitionId::from_str("0").is_err());
    assert!(TransitionId::from_str("bad").is_err());
    assert_eq!(max.into_inner(), 4096);
    assert!(TransitionId::try_new(0).is_err());
    assert!(TransitionId::try_new(4097).is_err());
}

#[test]
fn guard_tag_accepts_bounds_and_rejects_outside() {
    let min = GuardTag::const_new::<1>();
    let max = GuardTag::const_new::<1024>();
    assert_eq!(*min.as_inner(), 1);
    assert_eq!(GuardTag::try_new(1), Ok(min));
    assert_eq!(GuardTag::try_new(1024), Ok(max));
    assert_eq!(GuardTag::try_from(1u16), Ok(min));
    assert_eq!(GuardTag::from_str("1"), Ok(min));
    assert!(GuardTag::from_str("0").is_err());
    assert!(GuardTag::from_str("bad").is_err());
    assert_eq!(max.into_inner(), 1024);
    assert!(GuardTag::try_new(0).is_err());
    assert!(GuardTag::try_new(1025).is_err());
}

#[test]
fn port_kind_round_trips_wire_strings() {
    assert_eq!(PortKind::members(), &[PortKind::Dependency, PortKind::Control]);
    assert_eq!(PortKind::Dependency.as_str(), "dependency");
    assert_eq!(PortKind::Control.as_str(), "control");
    assert_eq!(PortKind::parse("dependency"), Ok(PortKind::Dependency));
    assert_eq!(PortKind::parse("control"), Ok(PortKind::Control));
    assert_eq!(PortKind::from_str("dependency"), Ok(PortKind::Dependency));
    assert_eq!(PortKind::from_str("control"), Ok(PortKind::Control));
    assert!(PortKind::parse("unknown").is_err());
    assert!(PortKind::from_str("unknown").is_err());
    assert_eq!(PortKind::Dependency.index(), 0);
    assert_eq!(PortKind::Control.index(), 1);
    assert_eq!(PortKind::verus_from_index(0), Some(PortKind::Dependency));
    assert_eq!(PortKind::verus_from_index(1), Some(PortKind::Control));
    assert_eq!(PortKind::verus_from_index(2), None);
    assert_eq!(PortKind::verus_parse_bytes(b"dependency"), Some(PortKind::Dependency));
    assert_eq!(PortKind::verus_parse_bytes(b"control"), Some(PortKind::Control));
    assert_eq!(PortKind::verus_parse_bytes(b"other"), None);
    assert_eq!(*PortKind::Dependency.refined_index().as_inner(), 0);
    assert_eq!(*PortKind::Control.refined_index().as_inner(), 1);
}

#[test]
fn workflow_endpoints_rejects_identical_places() {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    assert_eq!(
        WorkflowEndpoints::try_new(p1, p2).map(|ep| (*ep.entry(), *ep.exit(), ep.into_parts())),
        Ok((p1, p2, (p1, p2)))
    );
    assert_eq!(
        WorkflowEndpoints::try_new(p1, p1),
        Err(super::WorkflowEndpointsError::SameEntryAndExit)
    );
    assert!(WorkflowEndpoints::try_new_all(p1, p2).is_ok());
    assert!(WorkflowEndpoints::try_new_all(p1, p1).is_err());
    assert!(WorkflowEndpoints::try_new_all_capped(4, p1, p2).is_ok());
    assert!(WorkflowEndpoints::try_new_all_capped(4, p1, p1).is_err());
}

proptest! {
    #[test]
    fn place_id_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=4096).contains(&raw);
        assert_eq!(PlaceId::try_new(raw).is_ok(), expected_ok);
    }

    #[test]
    fn transition_id_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=4096).contains(&raw);
        assert_eq!(TransitionId::try_new(raw).is_ok(), expected_ok);
    }

    #[test]
    fn guard_tag_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=1024).contains(&raw);
        assert_eq!(GuardTag::try_new(raw).is_ok(), expected_ok);
    }
}

mod exit_output_fanout {
    use super::*;

    mod default {
        use super::*;

        #[test]
        fn returns_unit_fanout_one() {
            assert_eq!(ExitOutputFanout::default(), ExitOutputFanout::ONE);
            assert_eq!(ExitOutputFanout::default().as_u8(), 1);
        }
    }

    mod as_u8 {
        use super::*;

        #[test]
        fn returns_bounded_u8_for_min_mid_and_max() {
            assert_eq!(ExitOutputFanout::ONE.as_u8(), 1);
            assert_eq!(ExitOutputFanout::const_new::<40>().as_u8(), 40);
            assert_eq!(ExitOutputFanout::MAX.as_u8(), 64);
            assert_eq!(ExitOutputFanout::ONE.into_inner().get(), 1);
            assert_eq!(ExitOutputFanout::from_str("40").map(ExitOutputFanout::as_u8), Ok(40));
            assert!(ExitOutputFanout::from_str("0").is_err());
            assert!(ExitOutputFanout::from_str("65").is_err());
            assert!(ExitOutputFanout::from_str("bad").is_err());
        }
    }

    mod as_usize {
        use super::*;

        #[test]
        fn returns_bounded_usize_for_min_mid_and_max() {
            assert_eq!(ExitOutputFanout::ONE.as_usize(), 1);
            assert_eq!(ExitOutputFanout::const_new::<40>().as_usize(), 40);
            assert_eq!(ExitOutputFanout::MAX.as_usize(), 64);
        }
    }

    mod try_from_usize {
        use super::*;

        #[test]
        fn accepts_1_through_64_and_rejects_zero_and_above_max() {
            assert_eq!(ExitOutputFanout::try_from_usize(0), None);
            assert_eq!(ExitOutputFanout::try_from_usize(1), Some(ExitOutputFanout::ONE));
            assert_eq!(
                ExitOutputFanout::try_from_usize(40),
                Some(ExitOutputFanout::const_new::<40>())
            );
            assert_eq!(ExitOutputFanout::try_from_usize(64), Some(ExitOutputFanout::MAX));
            assert_eq!(ExitOutputFanout::try_from_usize(65), None);
            assert_eq!(ExitOutputFanout::try_from_usize(usize::MAX), None);
            let over = NonZeroU8::new(65).map(ExitOutputFanout::try_new);
            assert!(matches!(over, Some(Err(_))));
        }
    }
}
