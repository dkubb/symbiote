mod post_exit_group_reap_retries {
    use core::num::NonZeroU8;
    use core::str::FromStr as _;

    use symbiote_adapter_cli::{MAX_POST_EXIT_GROUP_REAP_RETRIES, PostExitGroupReapRetries};

    mod as_u8 {
        use super::*;

        #[test]
        fn returns_bounded_retry_count_and_rejects_out_of_range() {
            assert_eq!(PostExitGroupReapRetries::MAX.as_u8(), MAX_POST_EXIT_GROUP_REAP_RETRIES);
            for raw in 1..=MAX_POST_EXIT_GROUP_REAP_RETRIES {
                let parsed =
                    NonZeroU8::new(raw).and_then(|nz| PostExitGroupReapRetries::try_new(nz).ok());
                assert_eq!(parsed.map(PostExitGroupReapRetries::as_u8), Some(raw));
                assert_eq!(parsed.map(|r| r.into_inner().get()), Some(raw));
                let from_str = PostExitGroupReapRetries::from_str(&raw.to_string());
                assert_eq!(from_str.ok().map(PostExitGroupReapRetries::as_u8), Some(raw));
            }
            for bad in [MAX_POST_EXIT_GROUP_REAP_RETRIES + 1, u8::MAX] {
                let parsed = NonZeroU8::new(bad).map(PostExitGroupReapRetries::try_new);
                assert!(parsed.is_some_and(|res| res.is_err()));
                assert!(PostExitGroupReapRetries::from_str(&bad.to_string()).is_err());
            }
            assert!(PostExitGroupReapRetries::from_str("0").is_err());
            assert!(PostExitGroupReapRetries::from_str("invalid").is_err());
        }
    }

    mod decrement {
        use super::*;

        #[test]
        fn decrements_strictly_down_to_one_and_returns_none_at_one() {
            let mut current = Some(PostExitGroupReapRetries::MAX);
            for expected in (1..=MAX_POST_EXIT_GROUP_REAP_RETRIES).rev() {
                assert_eq!(current.map(PostExitGroupReapRetries::as_u8), Some(expected));
                current = current.and_then(PostExitGroupReapRetries::decrement);
            }
            assert_eq!(current, None);
        }
    }
}

mod post_exit_group_reap_state {
    use core::num::NonZeroU8;

    use symbiote_adapter_cli::{
        MAX_POST_EXIT_GROUP_REAP_RETRIES, PostExitGroupReapRetries, PostExitGroupReapState,
        PostExitGroupReapStep,
    };

    mod is_confirming {
        use super::*;

        #[test]
        fn returns_true_only_for_confirming_state() {
            assert!(!PostExitGroupReapState::Idle.is_confirming());
            assert!(
                PostExitGroupReapState::Confirming { remaining: PostExitGroupReapRetries::MAX }
                    .is_confirming()
            );
            assert!(!PostExitGroupReapState::Exhausted.is_confirming());
        }
    }

    mod is_exhausted {
        use super::*;

        #[test]
        fn returns_true_only_for_exhausted_state() {
            assert!(!PostExitGroupReapState::Idle.is_exhausted());
            assert!(
                !PostExitGroupReapState::Confirming { remaining: PostExitGroupReapRetries::MAX }
                    .is_exhausted()
            );
            assert!(PostExitGroupReapState::Exhausted.is_exhausted());
        }
    }

    mod on_group_members_remaining {
        use super::*;

        #[test]
        fn transitions_through_exact_bounded_retry_budget_then_absorbs_exhausted() {
            let mut state = PostExitGroupReapState::Idle;
            for expected_remaining in (1..=MAX_POST_EXIT_GROUP_REAP_RETRIES).rev() {
                let expected = PostExitGroupReapState::Confirming {
                    remaining: NonZeroU8::new(expected_remaining)
                        .and_then(|nz| PostExitGroupReapRetries::try_new(nz).ok())
                        .unwrap_or(PostExitGroupReapRetries::MAX),
                };
                assert_eq!(
                    state.on_group_members_remaining(),
                    PostExitGroupReapStep::ContinueWaiting(expected)
                );
                assert!(expected.is_confirming());
                assert!(!expected.is_exhausted());
                state = expected;
            }
            assert_eq!(
                state.on_group_members_remaining(),
                PostExitGroupReapStep::Exhausted(PostExitGroupReapState::Exhausted)
            );
            assert_eq!(
                PostExitGroupReapState::Exhausted.on_group_members_remaining(),
                PostExitGroupReapStep::Exhausted(PostExitGroupReapState::Exhausted)
            );
        }
    }
}
