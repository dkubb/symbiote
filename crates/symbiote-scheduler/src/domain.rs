//! Bounded `verin` domain types for `symbiote-scheduler`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

/// Maximum admitted in-flight `Job` count per `Session` in `1..=1024`.
///
/// Zero is invalid because a `Session` must admit at least one `Job` to make
/// progress. Values above `1024` are rejected to keep admission bounded.
#[verin::domain(1..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Capacity(usize);

/// Closed four-state classification of `SessionDisposition` priority.
///
/// Priority strictly follows declaration order: `Selected` outranks `Blocked`,
/// `Blocked` outranks `Stuck`, and `Stuck` outranks `Waiting`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DispositionKind {
    /// Ready `Created` `Job`s selected for submission within remaining capacity.
    #[verin(wire = "selected")]
    Selected,
    /// Active admitted `Job`s or exhausted capacity block new submissions.
    #[verin(wire = "blocked")]
    Blocked,
    /// Unmatched guarded `Token`s exist with zero ready transitions or pending expansions.
    #[verin(wire = "stuck")]
    Stuck,
    /// Quiescent `Session` awaiting materialization, expansion, or continuation.
    #[verin(wire = "waiting")]
    Waiting,
}

verin::verus! {
    impl Capacity {
        /// Return the underlying raw `usize` capacity bound in `1..=1024`.
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out == self@,
                1 <= out && out <= 1024,
        {
            *self.as_inner()
        }
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use verin::ClosedSet;

    use super::{Capacity, DispositionKind};

    mod capacity {
        use super::*;

        #[test]
        fn accepts_valid_bounds_and_rejects_out_of_range() {
            let min = Capacity::const_new::<1>();
            let max = Capacity::const_new::<1024>();
            assert_eq!(*min.as_inner(), 1);
            assert_eq!(max.into_inner(), 1024);
            assert_eq!(Capacity::try_new(1), Ok(min));
            assert_eq!(Capacity::try_new(1024), Ok(max));
            assert_eq!(Capacity::try_from(1usize), Ok(min));
            assert_eq!(Capacity::from_str("64").ok(), Capacity::try_new(64).ok());
            assert_eq!(min.to_string(), "1");
            assert!(Capacity::try_new(0).is_err());
            assert!(Capacity::try_new(1025).is_err());
            assert!(Capacity::from_str("0").is_err());
            assert!(Capacity::from_str("1025").is_err());
            assert!(Capacity::from_str("invalid").is_err());
            assert!(min < max);
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_out_of_range() {
            let cap = Capacity::const_new::<8>();
            assert_eq!(serde_json::to_string(&cap).ok().as_deref(), Some("8"));
            assert_eq!(serde_json::from_str::<Capacity>("8").ok(), Some(cap));
            assert!(serde_json::from_str::<Capacity>("0").is_err());
            assert!(serde_json::from_str::<Capacity>("1025").is_err());
            assert!(serde_json::from_str::<Capacity>("\"8\"").is_err());
        }

        mod as_usize {
            use super::*;

            #[test]
            fn returns_underlying_capacity_bound() {
                assert_eq!(Capacity::const_new::<1>().as_usize(), 1);
                assert_eq!(Capacity::const_new::<32>().as_usize(), 32);
                assert_eq!(Capacity::const_new::<1024>().as_usize(), 1024);
            }
        }
    }

    mod disposition_kind {
        use super::*;

        #[test]
        fn enforces_four_state_closed_set_and_priority_order() {
            assert_eq!(
                DispositionKind::members(),
                &[
                    DispositionKind::Selected,
                    DispositionKind::Blocked,
                    DispositionKind::Stuck,
                    DispositionKind::Waiting,
                ]
            );
            for (idx, &kind) in DispositionKind::members().iter().enumerate() {
                assert_eq!(kind.index(), idx);
                assert_eq!(*kind.refined_index().as_inner(), idx);
                assert_eq!(DispositionKind::verus_from_index(idx), Some(kind));
                assert_eq!(DispositionKind::parse(kind.as_str()), Ok(kind));
                assert_eq!(DispositionKind::from_str(kind.as_str()), Ok(kind));
                assert_eq!(
                    DispositionKind::verus_parse_bytes(kind.as_str().as_bytes()),
                    Some(kind)
                );
                assert_eq!(kind.to_string(), kind.as_str());
            }
            assert_eq!(DispositionKind::verus_from_index(4), None);
            assert_eq!(DispositionKind::verus_parse_bytes(b"unknown"), None);
            assert!(DispositionKind::parse("unknown").is_err());
            assert!(DispositionKind::from_str("unknown").is_err());
            assert!(DispositionKind::Selected < DispositionKind::Blocked);
            assert!(DispositionKind::Blocked < DispositionKind::Stuck);
            assert!(DispositionKind::Stuck < DispositionKind::Waiting);
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &kind in DispositionKind::members() {
                let encoded = serde_json::to_string(&kind);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<DispositionKind>(&json).ok(), Some(kind));
                }
            }
            assert!(serde_json::from_str::<DispositionKind>("\"unknown\"").is_err());
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use verin::ClosedSet;

    use super::{Capacity, DispositionKind};

    mod capacity {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_inclusive_bound(raw in 0usize..=4096) {
                let expected = (1..=1024).contains(&raw);
                let result = Capacity::try_new(raw);
                prop_assert_eq!(result.is_ok(), expected);
                if let Ok(cap) = result {
                    prop_assert_eq!(cap.into_inner(), raw);
                }
            }
        }

        mod as_usize {
            use super::*;

            proptest! {
                #[test]
                fn equals_validated_raw_value(raw in 1usize..=1024) {
                    let cap = Capacity::try_new(raw);
                    prop_assert_eq!(cap.map(Capacity::as_usize), Ok(raw));
                }
            }
        }
    }

    mod disposition_kind {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..4) {
                let kind = DispositionKind::members()[idx];
                prop_assert_eq!(kind.index(), idx);
                prop_assert_eq!(DispositionKind::verus_from_index(idx), Some(kind));
                prop_assert_eq!(DispositionKind::parse(kind.as_str()), Ok(kind));
                prop_assert_eq!(DispositionKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            }
        }
    }
}
