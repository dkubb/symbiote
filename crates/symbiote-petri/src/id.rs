//! Bounded identifier and classification types for `symbiote-petri`.

/// Bounded identifier for a `Place` inside a `PetriNet`.
///
/// Valid values lie in `1..=4096`.
#[verin::domain(1..=4096)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlaceId(u16);

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use proptest::prelude::*;

    use super::PlaceId;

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

    proptest! {
        #[test]
        fn place_id_matches_range(raw in any::<u16>()) {
            let expected_ok = (1..=4096).contains(&raw);
            assert_eq!(PlaceId::try_new(raw).is_ok(), expected_ok);
        }
    }
}
