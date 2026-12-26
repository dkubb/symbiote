#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::time::Duration;
use proptest::prelude::*;
use std::sync::Arc;
use symbiote_kernel::EpochMillis;

use super::{ClockPort, ManualClock, MonotonicInstant, SystemClock};

mod monotonic_instant {
    use super::*;

    mod saturating_add_millis {
        use super::*;

        proptest! {
            #[test]
            fn is_monotonic_and_consistent_with_duration_since(
                base in any::<u64>(),
                delta in any::<u64>(),
            ) {
                let start = MonotonicInstant::from_millis(base);
                let end = start.saturating_add_millis(delta);
                prop_assert!(end >= start);
                prop_assert!(end.has_reached(start));
                prop_assert_eq!(end.as_millis(), base.saturating_add(delta));
                prop_assert_eq!(end.saturating_duration_since(start), end.as_millis() - base);
                prop_assert_eq!(start.saturating_duration_since(end), 0);
                prop_assert_eq!(start.saturating_add(Duration::ZERO), start);
                prop_assert_eq!(
                    start.saturating_add(Duration::from_nanos(1)),
                    start.saturating_add_millis(1)
                );
                prop_assert_eq!(
                    start.saturating_add(Duration::from_millis(delta % 1000)),
                    start.saturating_add_millis(delta % 1000)
                );
                #[cfg(feature = "serde")]
                {
                    let json = serde_json::to_string(&start);
                    prop_assert!(json.is_ok());
                    if let Ok(s) = json {
                        prop_assert_eq!(serde_json::from_str::<MonotonicInstant>(&s).ok(), Some(start));
                    }
                }
            }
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

        proptest! {
            #[test]
            fn default_projects_arbitrary_monotonic_millis_from_zero_origin(
                raw in any::<u64>(),
            ) {
                let clock = MonotonicOnlyClock(MonotonicInstant::from_millis(raw));
                prop_assert_eq!(clock.now_epoch_millis(), EpochMillis::from_millis(raw));
            }

            #[test]
            fn reference_and_arc_impls_forward_anchored_epoch_millis(
                mono_ms in any::<u64>(),
                origin_ms in any::<u64>(),
            ) {
                let origin = EpochMillis::from_millis(origin_ms);
                let anchored =
                    Arc::new(ManualClock::at_epoch(MonotonicInstant::from_millis(mono_ms), origin));
                let clock_ref: &ManualClock = &anchored;
                let expected = origin.saturating_add_millis(mono_ms);
                prop_assert_eq!(ClockPort::now(&anchored), MonotonicInstant::from_millis(mono_ms));
                prop_assert_eq!(ClockPort::now(&clock_ref), MonotonicInstant::from_millis(mono_ms));
                prop_assert_eq!(ClockPort::now_epoch_millis(&anchored), expected);
                prop_assert_eq!(ClockPort::now_epoch_millis(&clock_ref), expected);
                ClockPort::sleep(&anchored, Duration::from_millis(1));
                ClockPort::sleep(&clock_ref, Duration::from_millis(2));
                prop_assert_eq!(anchored.sleep_count(), 2);

                let default_clock = ManualClock::default();
                prop_assert_eq!(default_clock.now(), MonotonicInstant::ZERO);
                let frozen = ManualClock::frozen(MonotonicInstant::from_millis(mono_ms));
                frozen.sleep(Duration::from_millis(50));
                prop_assert_eq!(frozen.now(), MonotonicInstant::from_millis(mono_ms));
                prop_assert_eq!(frozen.sleep_count(), 1);
            }
        }
    }
}

mod manual_clock {
    use super::*;

    mod clock_port {
        use super::*;

        proptest! {
            #[test]
            fn repeated_sleeps_advance_monotonic_and_epoch_monotonically(
                initial in 0u64..100_000,
                origin_ms in 0u64..1_000_000,
                steps in prop::collection::vec(0u64..10_000, 1..=32),
            ) {
                let origin = EpochMillis::from_millis(origin_ms);
                let clock = ManualClock::at_epoch(MonotonicInstant::from_millis(initial), origin);
                let mut prev = clock.now();
                for ms in steps {
                    clock.sleep(Duration::from_millis(ms));
                    let next = clock.now();
                    prop_assert!(next >= prev);
                    prop_assert_eq!(next.saturating_duration_since(prev), ms);
                    prop_assert_eq!(
                        clock.now_epoch_millis(),
                        origin.saturating_add_millis(next.as_millis())
                    );
                    prev = next;
                }
            }
        }
    }
}

mod system_clock {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn always_returns_unit_system_clock(_seed in any::<u8>()) {
                prop_assert_eq!(SystemClock::new(), SystemClock);
            }
        }
    }

    mod clock_port {
        use super::*;

        mod now {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn repeated_samples_advance_across_real_time(
                    samples in 1usize..=4,
                    wait_ms in 2u64..=5,
                ) {
                    let clock = SystemClock::new();
                    let start = clock.now();
                    let mut prev = start;
                    for _ in 0..samples {
                        let next = clock.now();
                        prop_assert!(next >= prev);
                        prev = next;
                    }
                    std::thread::sleep(Duration::from_millis(wait_ms));
                    let after = clock.now();
                    prop_assert!(after > start);
                }
            }
        }

        mod now_epoch_millis {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn tracks_os_clock_and_advances_across_real_time(wait_ms in 2u64..=5) {
                    let clock = SystemClock::new();
                    let os_before = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    let first = clock.now_epoch_millis().as_millis();
                    let os_after = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(u64::MAX, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    prop_assert!(first >= os_before && first <= os_after);
                    std::thread::sleep(Duration::from_millis(wait_ms));
                    let second = clock.now_epoch_millis().as_millis();
                    prop_assert!(second > first);
                }
            }
        }

        mod sleep {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(4))]

                #[test]
                fn sleeps_for_requested_millis_and_advances_monotonic_clock(
                    millis in 5u64..=10,
                ) {
                    let clock = SystemClock::new();
                    let requested = Duration::from_millis(millis);
                    let wall_before = std::time::Instant::now();
                    let before = clock.now();
                    clock.sleep(requested);
                    let wall_elapsed = wall_before.elapsed();
                    let after = clock.now();
                    prop_assert!(wall_elapsed >= requested);
                    prop_assert!(after.saturating_duration_since(before) >= millis);
                }
            }
        }
    }
}
