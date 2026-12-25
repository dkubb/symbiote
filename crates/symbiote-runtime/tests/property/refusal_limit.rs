use proptest::prelude::*;
use verin::ClosedSet as _;

use super::{MAX_STORED_REFUSALS_PER_JOB, RefusalLimit, RefusalRoom, refusal_room};

mod refusal_limit {
    use super::*;

    proptest! {
        #[test]
        fn refusal_room_matches_verified_spec_and_formats_all_variants(
            of_job in 0u32..=40,
            in_log in 0usize..=16,
            max_in_log in 0usize..=16,
            msg in "[a-z0-9_-]{1,12}",
        ) {
            let room = refusal_room(of_job, in_log, max_in_log);
            let expected = if of_job >= MAX_STORED_REFUSALS_PER_JOB {
                RefusalRoom::Full(RefusalLimit::Job)
            } else if in_log >= max_in_log {
                RefusalRoom::Full(RefusalLimit::Log)
            } else if of_job == MAX_STORED_REFUSALS_PER_JOB - 1 {
                RefusalRoom::Last(RefusalLimit::Job)
            } else if max_in_log - in_log == 1 {
                RefusalRoom::Last(RefusalLimit::Log)
            } else {
                RefusalRoom::Free
            };
            prop_assert_eq!(room, expected);

            let described = room.describe(&msg);
            prop_assert!(described.contains(&msg));
            match room {
                RefusalRoom::Last(RefusalLimit::Job) => {
                    prop_assert!(described.contains("of this job"));
                }
                RefusalRoom::Last(RefusalLimit::Log) => {
                    prop_assert!(described.contains("last refusal"));
                }
                RefusalRoom::Free | RefusalRoom::Full(_) => {
                    prop_assert_eq!(described, msg);
                }
            }

            // Closed-set wire round-trip for RefusalLimit.
            for (idx, &limit) in RefusalLimit::members().iter().enumerate() {
                prop_assert_eq!(limit.index(), idx);
                prop_assert_eq!(RefusalLimit::verus_from_index(idx), Some(limit));
                prop_assert_eq!(RefusalLimit::parse(limit.as_str()), Ok(limit));
            }
        }
    }
}
