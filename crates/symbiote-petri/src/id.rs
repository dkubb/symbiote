//! Bounded identifier and classification types for `symbiote-petri`.

use core::num::NonZeroU8;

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

/// Bounded positive transitive output fan-out (`1..=64`) represented by one
/// write to a `WorkflowNet`'s `exit` place during nested splicing.
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<ExitOutputFanout>` carries zero size overhead.
#[verin::domain(1..=64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExitOutputFanout(NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<ExitOutputFanout>>() == core::mem::size_of::<u8>());

impl ExitOutputFanout {
    /// Unit exit output fan-out (`1`).
    pub const ONE: Self = Self::const_new::<1>();

    /// Maximum bounded exit output fan-out (`64`).
    pub const MAX: Self = Self::const_new::<64>();

    /// Validate `raw` (`1..=64`) and construct an [`ExitOutputFanout`].
    #[inline]
    #[must_use]
    pub fn try_from_usize(raw: usize) -> Option<Self> {
        u8::try_from(raw).ok().and_then(NonZeroU8::new).and_then(|nz| Self::try_new(nz).ok())
    }
}

impl Default for ExitOutputFanout {
    #[inline]
    fn default() -> Self {
        Self::ONE
    }
}

verin::verus! {
    impl ExitOutputFanout {
        /// Return the underlying positive exit output fan-out (`1..=64`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= 64,
        {
            self.as_inner().get()
        }

        /// Return the underlying positive exit output fan-out as `usize` (`1..=64`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out as u8 == self@,
                1 <= out && out <= 64,
        {
            self.as_u8() as usize
        }
    }
}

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

/// Validated pair of distinct `entry` and `exit` `Place` identifiers for a `WorkflowNet`.
#[verin::model]
#[verin::check(
    SameEntryAndExit,
    "entry and exit places must differ",
    exec = Self::check_distinct,
    spec = Self::spec_distinct
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkflowEndpoints {
    /// Unique unwritten entry `Place`.
    entry: PlaceId,
    /// Unique unread exit `Place`.
    exit: PlaceId,
}

verin::verus! {
    impl WorkflowEndpoints {
        /// Specification predicate enforcing `entry@ != exit@`.
        pub open spec fn spec_distinct(entry: PlaceId, exit: PlaceId) -> bool {
            entry@ != exit@
        }

        /// Executable predicate matching [`Self::spec_distinct`].
        #[inline]
        fn check_distinct(entry: &PlaceId, exit: &PlaceId) -> (out: bool)
            ensures
                out == Self::spec_distinct(*entry, *exit),
        {
            *entry.as_inner() != *exit.as_inner()
        }
    }
}

#[cfg(test)]
mod tests {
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
}

#[cfg(test)]
mod proptests {
    use core::num::NonZeroU8;

    use proptest::prelude::*;

    use super::ExitOutputFanout;

    mod exit_output_fanout {
        use super::*;

        mod default {
            use super::*;

            proptest! {
                #[test]
                fn default_is_always_minimum_unit_fanout(raw in 1u8..=64u8) {
                    if let Some(nz) = NonZeroU8::new(raw)
                        && let Ok(val) = ExitOutputFanout::try_new(nz)
                    {
                        prop_assert!(ExitOutputFanout::default() <= val);
                        prop_assert_eq!(ExitOutputFanout::default(), ExitOutputFanout::ONE);
                    }
                }
            }
        }

        mod as_u8 {
            use super::*;

            proptest! {
                #[test]
                fn matches_raw_nonzero_u8_within_1_to_64(raw in 1u8..=255u8) {
                    if let Some(nz) = NonZeroU8::new(raw) {
                        let parsed = ExitOutputFanout::try_new(nz);
                        prop_assert_eq!(parsed.is_ok(), raw <= 64);
                        if let Ok(fanout) = parsed {
                            prop_assert_eq!(fanout.as_u8(), raw);
                        }
                    }
                }
            }
        }

        mod as_usize {
            use super::*;

            proptest! {
                #[test]
                fn matches_widened_u8_value(raw in 1u8..=64u8) {
                    if let Some(nz) = NonZeroU8::new(raw)
                        && let Ok(fanout) = ExitOutputFanout::try_new(nz)
                    {
                        prop_assert_eq!(fanout.as_usize(), usize::from(raw));
                    }
                }
            }
        }

        mod try_from_usize {
            use super::*;

            proptest! {
                #[test]
                fn accepts_if_and_only_if_within_1_to_64(raw in 0usize..=512usize) {
                    let parsed = ExitOutputFanout::try_from_usize(raw);
                    prop_assert_eq!(parsed.is_some(), (1..=64).contains(&raw));
                    if let Some(fanout) = parsed {
                        prop_assert_eq!(fanout.as_usize(), raw);
                    }
                }
            }
        }
    }
}
