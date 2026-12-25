//! Shared timeout, budget, and deadline calculation for a single CLI subprocess execution.

use core::num::NonZeroU64;

use symbiote_runtime::{ClockPort, EpochMillis, MonotonicInstant};

use crate::runner::{CliTimeoutSecs, timeout_secs_for_budget_ms};

verin::verus! {
    /// Return how many milliseconds a CLI execution starting at `now_ms` may take before
    /// `deadline_ms`, capped by `timeout`. Returns `0` when `deadline_ms` is already reached.
    const fn run_budget_ms(now_ms: u64, deadline_ms: u64, timeout: CliTimeoutSecs) -> (out: u64)
        ensures
            deadline_ms <= now_ms ==> out == 0,
            now_ms < deadline_ms && deadline_ms <= now_ms + timeout@ * 1_000 ==> out == deadline_ms - now_ms,
            now_ms + timeout@ * 1_000 < deadline_ms ==> out == timeout@ * 1_000,
    {
        let timeout_ms = timeout.as_millis();
        let remaining_ms = deadline_ms.saturating_sub(now_ms);
        if remaining_ms < timeout_ms { remaining_ms } else { timeout_ms }
    }
}

/// Time limits for one CLI subprocess attempt, derived from one monotonic start and timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CliRunLimits {
    started_at: MonotonicInstant,
    timeout: CliTimeoutSecs,
    /// Remaining milliseconds to the `Job` deadline or prior-attempt ceiling, if bounded.
    budget_ms: Option<NonZeroU64>,
}

impl CliRunLimits {
    /// Compute limits for a first attempt starting now, returning `None` if `deadline_epoch_ms`
    /// has already been reached.
    pub(crate) fn starting_now(
        timeout: CliTimeoutSecs,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &dyn ClockPort,
    ) -> Option<Self> {
        let started_at = clock.now();
        let Some(deadline_epoch) = deadline_epoch_ms else {
            return Some(Self { started_at, timeout, budget_ms: None });
        };
        let now_epoch = clock.now_epoch_millis();
        let budget_ms = NonZeroU64::new(run_budget_ms(
            now_epoch.as_millis(),
            deadline_epoch.as_millis(),
            timeout,
        ))?;
        Some(Self { started_at, timeout, budget_ms: Some(budget_ms) })
    }

    /// Compute limits for a second correction attempt of the same `Job`, sharing the remaining
    /// time of `self` and `deadline_epoch_ms`. Returns `None` if no time remains.
    pub(crate) fn second_run(
        self,
        deadline_epoch_ms: Option<EpochMillis>,
        clock: &dyn ClockPort,
    ) -> Option<Self> {
        let fresh = Self::starting_now(self.timeout, deadline_epoch_ms, clock)?;
        let left_ms = self.live_deadline().saturating_duration_since(fresh.started_at);
        let left_ms = fresh.budget_ms().map_or(left_ms, |budget_ms| budget_ms.min(left_ms));
        Some(Self { budget_ms: Some(NonZeroU64::new(left_ms)?), ..fresh })
    }

    /// Return the whole-second timeout ceiling, never shorter than `budget_ms`.
    pub(crate) fn timeout(self) -> CliTimeoutSecs {
        self.budget_ms()
            .map_or(self.timeout, |ms| timeout_secs_for_budget_ms(ms, Some(self.timeout)))
    }

    /// Return the exact millisecond budget when bounded by a deadline or prior attempt.
    pub(crate) fn budget_ms(self) -> Option<u64> {
        self.budget_ms.map(NonZeroU64::get)
    }

    /// Return the monotonic instant at which this attempt started.
    pub(crate) const fn started_at(self) -> MonotonicInstant {
        self.started_at
    }

    /// Return the monotonic instant at which this attempt expires.
    pub(crate) fn live_deadline(self) -> MonotonicInstant {
        let limit_ms = self.budget_ms().unwrap_or_else(|| self.timeout.as_millis());
        self.started_at.saturating_add_millis(limit_ms)
    }
}

#[cfg(test)]
#[path = "../tests/unit/run_limits.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/run_limits.rs"]
mod proptests;
