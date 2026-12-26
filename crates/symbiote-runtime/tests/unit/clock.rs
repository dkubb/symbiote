#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::time::Duration;
use std::sync::Arc;

use symbiote_kernel::EpochMillis;

use super::{ClockPort, ManualClock, MonotonicInstant, SystemClock};

mod monotonic_instant {
    use super::*;

    mod from_millis {
        use super::*;

        #[test]
        fn constructs_zero_and_explicit_offsets() {
            assert_eq!(MonotonicInstant::ZERO, MonotonicInstant::from_millis(0));
            assert_eq!(MonotonicInstant::from_millis(500).as_millis(), 500);
            assert_eq!(MonotonicInstant::from_millis(u64::MAX).as_millis(), u64::MAX);
        }
    }

    mod as_millis {
        use super::*;

        #[test]
        fn returns_underlying_millisecond_offset() {
            assert_eq!(MonotonicInstant::ZERO.as_millis(), 0);
            assert_eq!(MonotonicInstant::from_millis(42).as_millis(), 42);
        }
    }

    mod saturating_add_millis {
        use super::*;

        #[test]
        fn advances_within_bounds_and_saturates_at_max() {
            let t0 = MonotonicInstant::ZERO;
            assert_eq!(t0.saturating_add_millis(500), MonotonicInstant::from_millis(500));
            let max = MonotonicInstant::from_millis(u64::MAX);
            assert_eq!(max.saturating_add_millis(1), max);
        }
    }

    mod saturating_duration_since {
        use super::*;

        #[test]
        fn returns_elapsed_or_zero_when_earlier_is_greater() {
            let t0 = MonotonicInstant::ZERO;
            let t1 = MonotonicInstant::from_millis(500);
            assert_eq!(t1.saturating_duration_since(t0), 500);
            assert_eq!(t0.saturating_duration_since(t1), 0);
        }
    }

    mod has_reached {
        use super::*;

        #[test]
        fn returns_true_at_or_after_deadline_and_false_before() {
            let t0 = MonotonicInstant::ZERO;
            let t1 = MonotonicInstant::from_millis(500);
            assert!(t1.has_reached(t0));
            assert!(t1.has_reached(t1));
            assert!(!t0.has_reached(t1));
        }
    }

    mod saturating_add {
        use super::*;

        #[test]
        fn rounds_sub_millisecond_remainders_up_and_saturates_overflow() {
            let t1 = MonotonicInstant::from_millis(500);
            let max = MonotonicInstant::from_millis(u64::MAX);
            assert_eq!(t1.saturating_add(Duration::ZERO), t1);
            assert_eq!(
                t1.saturating_add(Duration::from_micros(1)),
                MonotonicInstant::from_millis(501)
            );
            assert_eq!(
                t1.saturating_add(Duration::from_millis(25)),
                MonotonicInstant::from_millis(525)
            );
            assert_eq!(t1.saturating_add(Duration::from_secs(u64::MAX)), max);
        }
    }

    #[cfg(feature = "serde")]
    mod serde {
        use super::*;

        #[test]
        fn roundtrips_as_json_u64() {
            let t1 = MonotonicInstant::from_millis(500);
            let json = serde_json::to_string(&t1).ok();
            assert_eq!(json.as_deref(), Some("500"));
            let decoded = json.and_then(|s| serde_json::from_str::<MonotonicInstant>(&s).ok());
            assert_eq!(decoded, Some(t1));
        }
    }
}

mod clock_port {
    use super::*;

    struct MonotonicOnlyClock(MonotonicInstant);

    impl ClockPort for MonotonicOnlyClock {
        fn now(&self) -> MonotonicInstant {
            self.0
        }

        fn sleep(&self, _duration: Duration) {}
    }

    mod now_epoch_millis {
        use super::*;

        #[test]
        fn default_projects_monotonic_millis_from_zero_origin() {
            let clock = MonotonicOnlyClock(MonotonicInstant::from_millis(750));
            assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(750));
        }

        #[test]
        fn reference_and_arc_impls_forward_to_inner_clock() {
            let anchored = Arc::new(ManualClock::at_epoch(
                MonotonicInstant::from_millis(100),
                EpochMillis::from_millis(1_700_000_000_000),
            ));
            let clock_ref: &ManualClock = &anchored;
            assert_eq!(ClockPort::now(&clock_ref), MonotonicInstant::from_millis(100));
            assert_eq!(
                ClockPort::now_epoch_millis(&anchored),
                EpochMillis::from_millis(1_700_000_000_100)
            );
            assert_eq!(
                ClockPort::now_epoch_millis(&clock_ref),
                EpochMillis::from_millis(1_700_000_000_100)
            );
            ClockPort::sleep(&clock_ref, Duration::from_millis(25));
            assert_eq!(ClockPort::now(&clock_ref), MonotonicInstant::from_millis(125));
            assert_eq!(
                ClockPort::now_epoch_millis(&clock_ref),
                EpochMillis::from_millis(1_700_000_000_125)
            );
        }
    }
}

mod manual_clock {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn starts_at_zero_with_zero_sleep_calls() {
            let clock = ManualClock::default();
            assert_eq!(clock.now(), MonotonicInstant::ZERO);
            assert_eq!(clock.now_epoch_millis(), EpochMillis::ZERO);
            assert_eq!(clock.sleep_count(), 0);
        }
    }

    mod at {
        use super::*;

        #[test]
        fn starts_at_specified_monotonic_instant() {
            let clock = ManualClock::at(MonotonicInstant::from_millis(250));
            assert_eq!(clock.now(), MonotonicInstant::from_millis(250));
            assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(250));
        }
    }

    mod at_epoch {
        use super::*;

        #[test]
        fn anchors_epoch_clock_to_origin_plus_monotonic_instant() {
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = ManualClock::at_epoch(MonotonicInstant::from_millis(100), origin);
            assert_eq!(clock.now(), MonotonicInstant::from_millis(100));
            assert_eq!(clock.now_epoch_millis(), origin.saturating_add_millis(100));
        }
    }

    mod frozen {
        use super::*;

        #[test]
        fn counts_sleeps_without_advancing_virtual_time() {
            let frozen = ManualClock::frozen(MonotonicInstant::from_millis(42));
            frozen.sleep(Duration::from_secs(10));
            assert_eq!(frozen.now(), MonotonicInstant::from_millis(42));
            assert_eq!(frozen.sleep_count(), 1);
        }
    }

    mod advance_millis {
        use super::*;

        #[test]
        fn advances_monotonic_and_epoch_timestamps_together() {
            let origin = EpochMillis::from_millis(1_700_000_000_000);
            let clock = ManualClock::at_epoch(MonotonicInstant::from_millis(100), origin);
            assert_eq!(clock.advance_millis(400), MonotonicInstant::from_millis(500));
            assert_eq!(clock.now(), MonotonicInstant::from_millis(500));
            assert_eq!(clock.now_epoch_millis(), origin.saturating_add_millis(500));
        }

        #[test]
        fn preserves_exact_sum_under_concurrent_advances() {
            let clock = Arc::new(ManualClock::new());
            let mut handles = Vec::new();
            for _ in 0..4 {
                let shared = Arc::clone(&clock);
                handles.push(std::thread::spawn(move || {
                    for _ in 0..2_000 {
                        let _ = shared.advance_millis(1);
                    }
                }));
            }
            for handle in handles {
                assert!(handle.join().is_ok());
            }
            assert_eq!(clock.now(), MonotonicInstant::from_millis(8_000));
        }
    }

    mod advance {
        use super::*;

        #[test]
        fn advances_by_rounded_duration_even_when_frozen() {
            let frozen = ManualClock::frozen(MonotonicInstant::from_millis(42));
            assert_eq!(
                frozen.advance(Duration::from_secs(2)),
                MonotonicInstant::from_millis(2_042)
            );
        }
    }

    mod sleep_count {
        use super::*;

        #[test]
        fn increments_for_each_sleep_call_through_wrappers() {
            let clock = Arc::new(ManualClock::new());
            let clock_ref: &dyn ClockPort = &*clock;
            clock_ref.sleep(Duration::from_millis(750));
            ClockPort::sleep(&Arc::clone(&clock), Duration::from_micros(50));
            assert_eq!(clock.now(), MonotonicInstant::from_millis(751));
            assert_eq!(clock.sleep_count(), 2);
        }
    }
}

mod system_clock {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn constructs_unit_system_clock() {
            assert_eq!(SystemClock::new(), SystemClock);
        }
    }

    mod clock_port {
        use super::*;

        mod now {
            use super::*;

            #[test]
            fn returns_advancing_monotonic_instants_across_real_time() {
                let clock = SystemClock::new();
                let before = clock.now();
                std::thread::sleep(Duration::from_millis(5));
                let after = clock.now();
                assert!(
                    after > before,
                    "expected monotonic time to advance: {before:?} -> {after:?}"
                );
            }
        }

        mod now_epoch_millis {
            use super::*;

            #[test]
            fn tracks_and_advances_real_unix_epoch_millis() {
                let clock = SystemClock::new();
                let os_before = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                let first = clock.now_epoch_millis().as_millis();
                let os_after = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(u64::MAX, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                assert!(first >= os_before && first <= os_after);
                std::thread::sleep(Duration::from_millis(5));
                let second = clock.now_epoch_millis().as_millis();
                assert!(second > first, "expected epoch millis to advance: {first} -> {second}");
            }
        }

        mod sleep {
            use super::*;

            #[test]
            fn blocks_for_requested_duration_and_advances_monotonic_clock() {
                let clock = SystemClock::new();
                let requested = Duration::from_millis(10);
                let wall_before = std::time::Instant::now();
                let before = clock.now();
                clock.sleep(requested);
                let wall_elapsed = wall_before.elapsed();
                let after = clock.now();
                assert!(
                    wall_elapsed >= requested,
                    "expected sleep to block for at least {requested:?}, elapsed={wall_elapsed:?}"
                );
                assert!(
                    after.saturating_duration_since(before) >= 10,
                    "expected monotonic clock to advance by at least 10 ms: {before:?} -> {after:?}"
                );
            }
        }
    }
}
