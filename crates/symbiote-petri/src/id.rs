//! Bounded identifier and classification types for `symbiote-petri`.

/// Bounded identifier for a `Place` inside a `PetriNet`.
///
/// Valid values lie in `1..=4096`.
#[verin::domain(1..=4096)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlaceId(u16);

/// Bounded identifier for a `Transition` inside a `PetriNet`.
///
/// Valid values lie in `1..=4096`.
#[verin::domain(1..=4096)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransitionId(u16);

/// Bounded identifier for a finite input-arc guard tag.
///
/// Valid values lie in `1..=1024`.
#[verin::domain(1..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GuardTag(u16);

/// Closed classification of an input arc on a `Transition`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PortKind {
    /// Supplies input data and guard matching.
    #[verin(wire = "dependency")]
    Dependency,
    /// Supplies synchronization and guard matching only.
    #[verin(wire = "control")]
    Control,
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use proptest::prelude::*;
    use verin::ClosedSet;

    use super::{GuardTag, PlaceId, PortKind, TransitionId};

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
}
