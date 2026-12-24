use core::time::Duration;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::clock::{ClockPort as _, ManualClock, MonotonicInstant};

use super::{
    ClockDrainWait, DrainWaitKind, DrainWaitPort, ManualDrainWait, atomic_saturating_add,
    drain_until,
};

mod drain_wait_kind {
    use super::*;

    #[test]
    fn exposes_distinct_wire_names_for_all_variants() {
        assert_eq!(DrainWaitKind::BlockedPoll.as_str(), "blocked_poll");
        assert_eq!(DrainWaitKind::WorkerDrain.as_str(), "worker_drain");
        assert_eq!(DrainWaitKind::OrphanCleanup.as_str(), "orphan_cleanup");
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_json_round_trips_valid_and_rejects_invalid_and_wrong_types() -> Result<(), String> {
        for (variant, expected_json) in [
            (DrainWaitKind::BlockedPoll, "\"blocked_poll\""),
            (DrainWaitKind::WorkerDrain, "\"worker_drain\""),
            (DrainWaitKind::OrphanCleanup, "\"orphan_cleanup\""),
        ] {
            let encoded = serde_json::to_string(&variant)
                .map_err(|err| format!("serialize {variant:?}: {err}"))?;
            assert_eq!(encoded, expected_json);
            let decoded: DrainWaitKind = serde_json::from_str(&encoded)
                .map_err(|err| format!("deserialize {encoded}: {err}"))?;
            assert_eq!(decoded, variant);
        }
        assert!(serde_json::from_str::<DrainWaitKind>("\"unknown_wait\"").is_err());
        assert!(serde_json::from_str::<DrainWaitKind>("\"\"").is_err());
        assert!(serde_json::from_str::<DrainWaitKind>("123").is_err());
        assert!(serde_json::from_str::<DrainWaitKind>("true").is_err());
        assert!(serde_json::from_str::<DrainWaitKind>("null").is_err());
        Ok(())
    }
}

mod atomic_saturating_add_tests {
    use super::*;

    #[test]
    fn saturates_at_u64_max_without_wrapping() {
        let counter = AtomicU64::new(u64::MAX - 3);
        atomic_saturating_add(&counter, 2);
        assert_eq!(counter.load(Ordering::Acquire), u64::MAX - 1);
        atomic_saturating_add(&counter, 10);
        assert_eq!(counter.load(Ordering::Acquire), u64::MAX);
    }
}

mod drain_wait_port {
    use super::*;

    #[test]
    fn reference_and_arc_forwarding_delegate_waits() {
        let wait = Arc::new(ManualDrainWait::standalone());
        let wait_ref: &ManualDrainWait = &wait;

        DrainWaitPort::wait(&wait_ref, DrainWaitKind::BlockedPoll, Duration::from_millis(5));
        DrainWaitPort::wait(&wait, DrainWaitKind::WorkerDrain, Duration::from_millis(7));

        assert_eq!(wait.wait_count(DrainWaitKind::BlockedPoll), 1);
        assert_eq!(wait.wait_count(DrainWaitKind::WorkerDrain), 1);
        assert_eq!(wait.wait_count(DrainWaitKind::OrphanCleanup), 0);
        assert_eq!(wait.total_wait_count(), 2);
        assert_eq!(wait.total_waited_millis(), 12);
        assert_eq!(wait.clock().now(), MonotonicInstant::from_millis(12));
    }
}

mod clock_drain_wait {
    use super::*;

    #[test]
    fn delegates_waits_to_injected_clock_port() {
        let clock = Arc::new(ManualClock::new());
        let wait = ClockDrainWait::new(Arc::clone(&clock));

        wait.wait(DrainWaitKind::BlockedPoll, Duration::from_millis(15));
        wait.wait(DrainWaitKind::OrphanCleanup, Duration::from_millis(25));

        assert_eq!(wait.clock().now(), MonotonicInstant::from_millis(40));
        assert_eq!(clock.sleep_count(), 2);
    }
}

mod manual_drain_wait {
    use super::*;

    #[test]
    fn tracks_per_kind_counts_and_advances_shared_virtual_clock() {
        let default_wait = ManualDrainWait::default();
        assert_eq!(default_wait.total_wait_count(), 0);
        assert_eq!(default_wait.total_waited_millis(), 0);

        let clock = Arc::new(ManualClock::at(MonotonicInstant::from_millis(100)));
        let wait = ManualDrainWait::new(Arc::clone(&clock));
        wait.wait(DrainWaitKind::BlockedPoll, Duration::from_micros(500));
        wait.wait(DrainWaitKind::WorkerDrain, Duration::from_millis(50));
        wait.wait(DrainWaitKind::OrphanCleanup, Duration::from_secs(5));
        wait.wait(DrainWaitKind::OrphanCleanup, Duration::ZERO);

        assert_eq!(wait.wait_count(DrainWaitKind::BlockedPoll), 1);
        assert_eq!(wait.wait_count(DrainWaitKind::WorkerDrain), 1);
        assert_eq!(wait.wait_count(DrainWaitKind::OrphanCleanup), 2);
        assert_eq!(wait.total_wait_count(), 4);
        assert_eq!(wait.total_waited_millis(), 5_051);
        assert_eq!(clock.now(), MonotonicInstant::from_millis(5_151));
    }
}

mod drain_until_tests {
    use super::*;

    #[test]
    fn returns_immediately_when_first_poll_is_ready() {
        let wait = ManualDrainWait::standalone();
        let outcome: Result<Option<u32>, &str> =
            drain_until(&wait, DrainWaitKind::WorkerDrain, Duration::from_millis(10), 5, || {
                Ok(Some(42))
            });
        assert_eq!(outcome, Ok(Some(42)));
        assert_eq!(wait.total_wait_count(), 0);
    }

    #[test]
    fn waits_between_pending_polls_until_ready_or_exhausted_or_error() {
        fn run_case(
            wait: &ManualDrainWait,
            kind: DrainWaitKind,
            interval: Duration,
            max_polls: usize,
            mut steps: std::collections::VecDeque<Result<Option<usize>, &'static str>>,
        ) -> Result<Option<usize>, &'static str> {
            drain_until(wait, kind, interval, max_polls, || steps.pop_front().unwrap_or(Ok(None)))
        }

        let wait = ManualDrainWait::standalone();
        let ready = run_case(
            &wait,
            DrainWaitKind::WorkerDrain,
            Duration::from_millis(25),
            5,
            std::collections::VecDeque::from([Ok(None), Ok(None), Ok(Some(3))]),
        );
        assert_eq!(ready, Ok(Some(3)));
        assert_eq!(wait.wait_count(DrainWaitKind::WorkerDrain), 2);
        assert_eq!(wait.total_waited_millis(), 50);

        let exhausted = run_case(
            &wait,
            DrainWaitKind::BlockedPoll,
            Duration::from_millis(10),
            3,
            std::collections::VecDeque::new(),
        );
        assert_eq!(exhausted, Ok(None));
        assert_eq!(wait.wait_count(DrainWaitKind::BlockedPoll), 2);

        let zero_polls = run_case(
            &wait,
            DrainWaitKind::OrphanCleanup,
            Duration::from_millis(10),
            0,
            std::collections::VecDeque::from([Err("unreachable")]),
        );
        assert_eq!(zero_polls, Ok(None));
        assert_eq!(wait.wait_count(DrainWaitKind::OrphanCleanup), 0);

        let errored = run_case(
            &wait,
            DrainWaitKind::OrphanCleanup,
            Duration::from_millis(10),
            4,
            std::collections::VecDeque::from([Err("boom")]),
        );
        assert_eq!(errored, Err("boom"));
        assert_eq!(wait.wait_count(DrainWaitKind::OrphanCleanup), 0);
    }
}
