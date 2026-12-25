use core::num::NonZeroU16;

use proptest::prelude::*;
use symbiote_runtime::{EpochMillis, ManualClock, MonotonicInstant};

use super::{CliRunLimits, run_budget_ms};
use crate::runner::CliTimeoutSecs;

mod run_limits_contracts {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn starting_now_and_second_run_enforce_deadline_and_timeout_ceilings(
            timeout_raw in 2u16..=120,
            origin_ms in 1_000u64..100_000,
            extra_ms in 1u64..200_000,
            elapsed_ms in 1u64..5_000,
        ) {
            if let Some(timeout) = NonZeroU16::new(timeout_raw).and_then(|nz| CliTimeoutSecs::try_new(nz).ok()) {
                let timeout_ms = timeout.as_millis();
                prop_assert_eq!(run_budget_ms(origin_ms, origin_ms, timeout), 0);
                let b = run_budget_ms(origin_ms, origin_ms.saturating_add(extra_ms), timeout);
                prop_assert_eq!(b, extra_ms.min(timeout_ms));

                let clock = ManualClock::at_epoch(MonotonicInstant::ZERO, EpochMillis::from_millis(origin_ms));

                // Unbounded deadline path.
                let unbounded = CliRunLimits::starting_now(timeout, None, &clock);
                prop_assert!(unbounded.is_some());
                if let Some(lim) = unbounded {
                    prop_assert_eq!(lim.timeout(), timeout);
                    prop_assert_eq!(lim.budget_ms(), None);
                    prop_assert_eq!(lim.started_at(), MonotonicInstant::ZERO);
                    prop_assert_eq!(lim.live_deadline(), MonotonicInstant::from_millis(timeout_ms));

                    // Advance less than timeout -> second_run succeeds with remaining time.
                    let step = elapsed_ms.min(timeout_ms - 1);
                    let _ = clock.advance_millis(step);
                    let second = lim.second_run(None, &clock);
                    prop_assert!(second.is_some());
                    if let Some(sec) = second {
                        prop_assert_eq!(sec.budget_ms(), Some(timeout_ms - step));
                        prop_assert!(sec.timeout().as_u16() <= timeout.as_u16());
                    }

                    // Advance past live_deadline -> second_run returns None.
                    let _ = clock.advance_millis(timeout_ms);
                    prop_assert_eq!(lim.second_run(None, &clock), None);
                }

                // Bounded deadline path: past/equal deadline returns None; future deadline bounds budget and second_run.
                let clock2 = ManualClock::at_epoch(MonotonicInstant::ZERO, EpochMillis::from_millis(origin_ms));
                prop_assert_eq!(
                    CliRunLimits::starting_now(timeout, Some(EpochMillis::from_millis(origin_ms)), &clock2),
                    None
                );
                let deadline = EpochMillis::from_millis(origin_ms.saturating_add(extra_ms));
                let bounded = CliRunLimits::starting_now(timeout, Some(deadline), &clock2);
                prop_assert!(bounded.is_some());
                if let Some(lim) = bounded {
                    prop_assert_eq!(lim.budget_ms(), Some(extra_ms.min(timeout_ms)));
                    prop_assert!(lim.timeout().as_u16() <= timeout.as_u16());
                    // Second run with tighter epoch deadline than first attempt's live_deadline.
                    let tighter = EpochMillis::from_millis(origin_ms + 1);
                    let sec_tight = lim.second_run(Some(tighter), &clock2);
                    prop_assert!(sec_tight.is_some());
                    if let Some(s) = sec_tight {
                        prop_assert_eq!(s.budget_ms(), Some(1));
                    }
                    // Second run when epoch deadline already reached returns None.
                    let expired_dl = EpochMillis::from_millis(origin_ms);
                    prop_assert_eq!(lim.second_run(Some(expired_dl), &clock2), None);
                }
            }
        }
    }
}
