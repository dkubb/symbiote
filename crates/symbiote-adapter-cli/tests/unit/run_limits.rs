use symbiote_runtime::{ClockPort as _, EpochMillis, ManualClock};

use super::CliRunLimits;
use crate::runner::CliTimeoutSecs;

#[test]
fn starting_now_derives_timeout_budget_and_live_deadline() {
    let clock = ManualClock::new();
    let timeout = CliTimeoutSecs::const_new::<5>();
    let without_deadline = CliRunLimits::starting_now(timeout, None, &clock);
    let checked = without_deadline.map(|limits| {
        assert_eq!(limits.timeout(), timeout);
        assert_eq!(limits.budget_ms(), None);
        assert_eq!(limits.started_at(), clock.now());
        assert_eq!(limits.live_deadline(), clock.now().saturating_add_millis(5_000));
    });
    assert_eq!(checked, Some(()));

    let now_ms = clock.now_epoch_millis().as_millis();
    assert_eq!(
        CliRunLimits::starting_now(timeout, Some(EpochMillis::from_millis(now_ms)), &clock),
        None
    );
    assert_eq!(
        CliRunLimits::starting_now(timeout, Some(EpochMillis::from_millis(0)), &clock),
        None
    );

    let short =
        CliRunLimits::starting_now(timeout, Some(EpochMillis::from_millis(now_ms + 1_200)), &clock);
    assert_eq!(short.and_then(CliRunLimits::budget_ms), Some(1_200));
    assert_eq!(short.map(CliRunLimits::timeout), Some(CliTimeoutSecs::const_new::<2>()));

    let long = CliRunLimits::starting_now(
        timeout,
        Some(EpochMillis::from_millis(now_ms + 60_000)),
        &clock,
    );
    assert_eq!(long.and_then(CliRunLimits::budget_ms), Some(5_000));
    assert_eq!(long.map(CliRunLimits::timeout), Some(timeout));
}

#[test]
fn second_run_may_take_only_what_the_first_one_left() {
    let checked = (|| -> Option<()> {
        let clock = ManualClock::new();
        let first = CliRunLimits::starting_now(CliTimeoutSecs::const_new::<2>(), None, &clock)?;
        let _ = clock.advance_millis(1_999);
        let second = first.second_run(None, &clock)?;
        assert_eq!((second.budget_ms(), second.started_at()), (Some(1), clock.now()));
        assert_eq!(second.live_deadline(), first.live_deadline());
        let _ = clock.advance_millis(1);
        assert_eq!(first.second_run(None, &clock), None);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn second_run_also_ends_at_the_deadline_of_the_job() {
    let checked = (|| -> Option<()> {
        let clock = ManualClock::new();
        let first = CliRunLimits::starting_now(CliTimeoutSecs::const_new::<5>(), None, &clock)?;
        let now_ms = clock.now_epoch_millis().as_millis();
        let budget = |deadline_ms| {
            let deadline = EpochMillis::from_millis(deadline_ms);
            first.second_run(Some(deadline), &clock).and_then(CliRunLimits::budget_ms)
        };
        assert_eq!(budget(now_ms), None);
        assert_eq!(budget(now_ms + 1), Some(1));
        assert_eq!(budget(now_ms + 5_001), Some(5_000));
        let _ = clock.advance_millis(1_000);
        assert_eq!(budget(now_ms + 60_000), Some(4_000));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
