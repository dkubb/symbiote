use core::time::Duration;
use std::sync::Arc;

use proptest::prelude::*;

use crate::clock::{ClockPort as _, ManualClock, MonotonicInstant};

use super::{ClockDrainWait, DrainWaitKind, DrainWaitPort, ManualDrainWait, drain_until};

fn arb_wait_kind() -> impl Strategy<Value = DrainWaitKind> {
    prop_oneof![
        Just(DrainWaitKind::BlockedPoll),
        Just(DrainWaitKind::WorkerDrain),
        Just(DrainWaitKind::OrphanCleanup),
    ]
}

mod manual_drain_wait {
    use super::*;

    proptest! {
        #[test]
        fn accumulates_counts_and_virtual_clock_monotonically(
            initial_ms in 0u64..1_000_000,
            waits in prop::collection::vec((arb_wait_kind(), 0u64..5_000), 1..=16),
        ) {
            let clock = Arc::new(ManualClock::at(MonotonicInstant::from_millis(initial_ms)));
            let wait = ManualDrainWait::new(Arc::clone(&clock));
            let mut expected_blocked = 0u64;
            let mut expected_worker = 0u64;
            let mut expected_orphan = 0u64;
            let mut expected_ms = 0u64;
            for (kind, ms) in waits {
                wait.wait(kind, Duration::from_millis(ms));
                match kind {
                    DrainWaitKind::BlockedPoll => expected_blocked += 1,
                    DrainWaitKind::WorkerDrain => expected_worker += 1,
                    DrainWaitKind::OrphanCleanup => expected_orphan += 1,
                }
                expected_ms += ms;
            }
            prop_assert_eq!(wait.wait_count(DrainWaitKind::BlockedPoll), expected_blocked);
            prop_assert_eq!(wait.wait_count(DrainWaitKind::WorkerDrain), expected_worker);
            prop_assert_eq!(wait.wait_count(DrainWaitKind::OrphanCleanup), expected_orphan);
            prop_assert_eq!(
                wait.total_wait_count(),
                expected_blocked + expected_worker + expected_orphan
            );
            prop_assert_eq!(wait.total_waited_millis(), expected_ms);
            prop_assert_eq!(clock.now().as_millis(), initial_ms + expected_ms);
        }
    }
}

mod clock_drain_wait {
    use super::*;

    proptest! {
        #[test]
        fn forwards_exact_durations_to_clock_port(
            kind in arb_wait_kind(),
            durations_ms in prop::collection::vec(0u64..10_000, 1..=12),
        ) {
            let clock = Arc::new(ManualClock::new());
            let wait = ClockDrainWait::new(Arc::clone(&clock));
            let mut expected_total = 0u64;
            for ms in &durations_ms {
                wait.wait(kind, Duration::from_millis(*ms));
                expected_total += *ms;
            }
            prop_assert_eq!(clock.now().as_millis(), expected_total);
            prop_assert_eq!(clock.sleep_count(), u64::try_from(durations_ms.len()).unwrap_or(0));
        }
    }
}

mod drain_until_props {
    use super::*;

    proptest! {
        #[test]
        fn performs_exactly_target_minus_one_waits_when_ready_within_budget(
            kind in arb_wait_kind(),
            poll_ms in 1u64..=500,
            max_polls in 1usize..=16,
            ready_at_offset in 0usize..16,
        ) {
            let ready_at = (ready_at_offset % max_polls) + 1;
            let wait = ManualDrainWait::standalone();
            let mut polls = 0usize;
            let res: Result<Option<usize>, ()> = drain_until(
                &wait,
                kind,
                Duration::from_millis(poll_ms),
                max_polls,
                || {
                    polls += 1;
                    Ok((polls == ready_at).then_some(polls))
                },
            );
            prop_assert_eq!(res, Ok(Some(ready_at)));
            let expected_waits = u64::try_from(ready_at - 1).unwrap_or(0);
            prop_assert_eq!(wait.wait_count(kind), expected_waits);
            prop_assert_eq!(wait.total_waited_millis(), expected_waits * poll_ms);
        }
    }
}
