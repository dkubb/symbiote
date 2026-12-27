mod post_exit_group_reap_retries {
    use core::num::NonZeroU8;
    use core::str::FromStr as _;

    use proptest::prelude::*;
    use symbiote_adapter_cli::{MAX_POST_EXIT_GROUP_REAP_RETRIES, PostExitGroupReapRetries};

    mod as_u8 {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_valid_range_and_rejects_out_of_range(raw in 1u8..=u8::MAX) {
                let parsed = NonZeroU8::new(raw).map(PostExitGroupReapRetries::try_new);
                let from_str = PostExitGroupReapRetries::from_str(&raw.to_string());
                if raw <= MAX_POST_EXIT_GROUP_REAP_RETRIES {
                    let ok = parsed.and_then(Result::ok);
                    prop_assert_eq!(ok.map(PostExitGroupReapRetries::as_u8), Some(raw));
                    prop_assert_eq!(ok.map(|r| r.into_inner().get()), Some(raw));
                    prop_assert_eq!(from_str.ok().map(PostExitGroupReapRetries::as_u8), Some(raw));
                } else {
                    prop_assert!(parsed.is_some_and(|res| res.is_err()));
                    prop_assert!(from_str.is_err());
                }
                prop_assert!(PostExitGroupReapRetries::from_str("0").is_err());
                prop_assert!(PostExitGroupReapRetries::from_str("invalid").is_err());
            }
        }
    }

    mod decrement {
        use super::*;

        proptest! {
            #[test]
            fn decrements_by_one_until_one_returns_none(
                raw in 1u8..=MAX_POST_EXIT_GROUP_REAP_RETRIES,
            ) {
                let retries = NonZeroU8::new(raw)
                    .and_then(|nz| PostExitGroupReapRetries::try_new(nz).ok());
                prop_assert!(retries.is_some());
                if let Some(retries) = retries {
                    let next = retries.decrement();
                    if raw == 1 {
                        prop_assert_eq!(next, None);
                    } else {
                        prop_assert_eq!(next.map(PostExitGroupReapRetries::as_u8), Some(raw - 1));
                    }
                }
            }
        }
    }
}

mod post_exit_group_reap_state {
    use core::num::NonZeroU8;

    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        MAX_POST_EXIT_GROUP_REAP_RETRIES, PostExitGroupReapRetries, PostExitGroupReapState,
        PostExitGroupReapStep,
    };

    fn state_strategy() -> impl Strategy<Value = PostExitGroupReapState> {
        prop_oneof![
            Just(PostExitGroupReapState::Idle),
            (1u8..=MAX_POST_EXIT_GROUP_REAP_RETRIES).prop_map(|raw| {
                let remaining = NonZeroU8::new(raw)
                    .and_then(|nz| PostExitGroupReapRetries::try_new(nz).ok())
                    .unwrap_or(PostExitGroupReapRetries::MAX);
                PostExitGroupReapState::Confirming { remaining }
            }),
            Just(PostExitGroupReapState::Exhausted),
        ]
    }

    mod is_confirming {
        use super::*;

        proptest! {
            #[test]
            fn matches_confirming_variant_exclusively(state in state_strategy()) {
                prop_assert_eq!(
                    state.is_confirming(),
                    matches!(state, PostExitGroupReapState::Confirming { .. })
                );
            }
        }
    }

    mod is_exhausted {
        use super::*;

        proptest! {
            #[test]
            fn matches_exhausted_variant_exclusively(state in state_strategy()) {
                prop_assert_eq!(
                    state.is_exhausted(),
                    matches!(state, PostExitGroupReapState::Exhausted)
                );
            }
        }
    }

    mod on_group_members_remaining {
        use super::*;

        proptest! {
            #[test]
            fn strictly_decreases_measure_and_absorbs_at_exhausted(state in state_strategy()) {
                let step = state.on_group_members_remaining();
                match state {
                    PostExitGroupReapState::Idle => {
                        prop_assert_eq!(
                            step,
                            PostExitGroupReapStep::ContinueWaiting(
                                PostExitGroupReapState::Confirming {
                                    remaining: PostExitGroupReapRetries::MAX,
                                }
                            )
                        );
                    }
                    PostExitGroupReapState::Confirming { remaining } if remaining.as_u8() == 1 => {
                        prop_assert_eq!(
                            step,
                            PostExitGroupReapStep::Exhausted(PostExitGroupReapState::Exhausted)
                        );
                    }
                    PostExitGroupReapState::Confirming { remaining } => {
                        let expected_next = NonZeroU8::new(remaining.as_u8() - 1)
                            .and_then(|nz| PostExitGroupReapRetries::try_new(nz).ok())
                            .unwrap_or(PostExitGroupReapRetries::MAX);
                        prop_assert_eq!(
                            step,
                            PostExitGroupReapStep::ContinueWaiting(
                                PostExitGroupReapState::Confirming { remaining: expected_next }
                            )
                        );
                    }
                    PostExitGroupReapState::Exhausted => {
                        prop_assert_eq!(
                            step,
                            PostExitGroupReapStep::Exhausted(PostExitGroupReapState::Exhausted)
                        );
                    }
                }
            }
        }
    }
}
