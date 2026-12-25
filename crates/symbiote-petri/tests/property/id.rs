use core::num::NonZeroU8;

use proptest::prelude::*;

use super::{ExitOutputFanout, GuardTag, PlaceId, TransitionId};

proptest! {
    #[test]
    fn place_id_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=4096).contains(&raw);
        prop_assert_eq!(PlaceId::try_from_u16(raw).is_some(), expected_ok);
    }

    #[test]
    fn transition_id_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=4096).contains(&raw);
        prop_assert_eq!(TransitionId::try_from_u16(raw).is_some(), expected_ok);
    }

    #[test]
    fn guard_tag_matches_range(raw in any::<u16>()) {
        let expected_ok = (1..=1024).contains(&raw);
        prop_assert_eq!(GuardTag::try_from_u16(raw).is_some(), expected_ok);
    }
}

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

    mod saturating_from_usize {
        use super::*;

        proptest! {
            #[test]
            fn clamps_every_usize_into_1_to_64(raw in prop_oneof![0usize..=512usize, any::<usize>()]) {
                let fanout = ExitOutputFanout::saturating_from_usize(raw);
                let expected = raw.clamp(1, 64);
                prop_assert_eq!(fanout.as_usize(), expected);
            }
        }
    }
}
