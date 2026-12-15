use alloc::borrow::ToOwned;

use proptest::prelude::*;

use super::{PlanFilter, TaskId, TaskStatus};

mod task_id {
    use super::*;

    fn is_allowed(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/')
    }

    proptest! {
        #[test]
        fn try_new_matches_trimmed_alphabet_and_bounds(raw in "[a-zA-Z0-9_./: \\t-]{0,140}") {
            let trimmed = raw.trim_ascii().to_owned();
            let expected = !trimmed.is_empty()
                && trimmed.len() <= 128
                && trimmed.bytes().all(is_allowed);
            let parsed = TaskId::try_new(raw);
            prop_assert_eq!(parsed.is_ok(), expected);
            if let Ok(id) = parsed {
                prop_assert_eq!(id.as_str(), trimmed.as_str());
                prop_assert_eq!(id.first_byte(), trimmed.as_bytes()[0]);
            }
        }
    }
}

mod plan_filter {
    use super::*;

    proptest! {
        #[test]
        fn admission_is_monotonic_across_filters(idx in 0usize..4) {
            let status = [
                TaskStatus::Pending,
                TaskStatus::Active,
                TaskStatus::Completed,
                TaskStatus::Error,
            ][idx];
            if PlanFilter::PendingOnly.allows_status(status) {
                prop_assert!(PlanFilter::Runnable.allows_status(status));
            }
            if PlanFilter::Runnable.allows_status(status) {
                prop_assert!(PlanFilter::All.allows_status(status));
            }
        }
    }
}
