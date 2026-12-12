//! Deterministic fault-injecting [`EventLogStore`] wrapper for DST store-fault chaos.

use symbiote_event_log::{Accepted, EventId};
use symbiote_kernel::Fact;
use symbiote_runtime::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};

use crate::fault::Percent;
use crate::rng::{SimRng, SimSeed};

/// Default upper bound on consecutive transient faults injected before forcing a write through.
const DEFAULT_MAX_CONSECUTIVE_FAULTS: usize = 2;

/// Deterministic fault-injecting [`EventLogStore`] wrapping [`InMemoryEventLogStore`].
///
/// Injects seeded transient [`StoreError::Backend`] failures on
/// `persist_accepted` and `persist_rejected` without mutating durable state,
/// bounded by `max_consecutive_faults` so retry loops always make finite
/// progress even when `fault_pct` is `Percent::HUNDRED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultyEventLogStore {
    inner: InMemoryEventLogStore,
    rng: SimRng,
    fault_pct: Percent,
    max_consecutive_faults: usize,
    consecutive_faults: usize,
    injected_accepted_faults: usize,
    injected_rejected_faults: usize,
}

impl FaultyEventLogStore {
    /// Construct a fresh [`FaultyEventLogStore`] driven by `seed` and `fault_pct`.
    #[inline]
    #[must_use]
    pub const fn new(seed: SimSeed, fault_pct: Percent) -> Self {
        Self {
            inner: InMemoryEventLogStore::new(),
            rng: SimRng::new(seed),
            fault_pct,
            max_consecutive_faults: DEFAULT_MAX_CONSECUTIVE_FAULTS,
            consecutive_faults: 0,
            injected_accepted_faults: 0,
            injected_rejected_faults: 0,
        }
    }

    /// Override the maximum number of consecutive transient faults injected before allowing a write.
    #[inline]
    #[must_use]
    pub const fn with_max_consecutive_faults(mut self, max_consecutive_faults: usize) -> Self {
        self.max_consecutive_faults = max_consecutive_faults;
        self
    }

    /// Borrow the underlying durable [`InMemoryEventLogStore`].
    #[inline]
    #[must_use]
    pub const fn inner(&self) -> &InMemoryEventLogStore {
        &self.inner
    }

    /// Return the configured transient persistence fault probability.
    #[inline]
    #[must_use]
    pub const fn fault_pct(&self) -> Percent {
        self.fault_pct
    }

    /// Return how many transient faults were injected during `persist_accepted`.
    #[inline]
    #[must_use]
    pub const fn injected_accepted_faults(&self) -> usize {
        self.injected_accepted_faults
    }

    /// Return how many transient faults were injected during `persist_rejected`.
    #[inline]
    #[must_use]
    pub const fn injected_rejected_faults(&self) -> usize {
        self.injected_rejected_faults
    }

    /// Return total transient persistence faults injected across accepted and rejected writes.
    #[inline]
    #[must_use]
    pub const fn total_injected_faults(&self) -> usize {
        self.injected_accepted_faults + self.injected_rejected_faults
    }

    const fn should_inject_fault(&mut self) -> bool {
        if self.fault_pct.is_zero() || self.max_consecutive_faults == 0 {
            return false;
        }
        if self.consecutive_faults >= self.max_consecutive_faults {
            self.consecutive_faults = 0;
            return false;
        }
        if self.rng.chance_percent(self.fault_pct.as_u8()) {
            self.consecutive_faults += 1;
            true
        } else {
            self.consecutive_faults = 0;
            false
        }
    }
}

impl EventLogStore for FaultyEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
        if self.should_inject_fault() {
            self.injected_accepted_faults += 1;
            return Err(StoreError::Backend(format!(
                "simulated transient store I/O failure persisting accepted event {}",
                event.id()
            )));
        }
        self.inner.persist_accepted(event)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        if self.should_inject_fault() {
            self.injected_rejected_faults += 1;
            return Err(StoreError::Backend(format!(
                "simulated transient store I/O failure persisting rejected event {id}"
            )));
        }
        self.inner.persist_rejected(id, reason)
    }
}

#[cfg(test)]
mod tests {
    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextId, ContextStore};
    use symbiote_event_log::{Accepted, EventId, Proposal};
    use symbiote_kernel::{CapabilityId, Command, ExecutionState, Fact, JobId, SessionId};
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{
        Coordinator, DeterministicEnv, EventLogStore, RuntimeError, StoreError, TickOutcome,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::FaultyEventLogStore;
    use crate::fault::{FaultProfile, Percent};
    use crate::oracle::{check_step_invariants, check_store_parity, verify_replay_confluence};
    use crate::rng::SimSeed;
    use crate::worker::{CancelRaceMode, CapabilityBehavior, SimWorker};

    fn sample_accepted(seq: u64) -> Option<Accepted<Fact>> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let id = EventId::try_new(1, seq).ok()?;
        let mut state = ExecutionState::new();
        state
            .apply(Proposal::new(
                id,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                },
            ))
            .ok()
    }

    mod faulty_event_log_store {
        use super::*;

        #[test]
        fn injects_transient_faults_without_mutating_inner_and_respects_consecutive_cap() {
            let checked =
                sample_accepted(1).zip(EventId::try_new(2, 1).ok()).map(|(ev, rej_id)| {
                    // Clean percentage injects zero faults.
                    let mut clean = FaultyEventLogStore::new(SimSeed(1), Percent::ZERO);
                    assert_eq!(clean.fault_pct(), Percent::ZERO);
                    assert_eq!(clean.persist_accepted(&ev), Ok(()));
                    assert_eq!(clean.persist_rejected(rej_id, "refused"), Ok(()));
                    assert_eq!(clean.total_injected_faults(), 0);
                    assert_eq!(clean.inner().accepted().len(), 1);
                    assert_eq!(clean.inner().rejected_reasons().len(), 1);

                    // Zero consecutive cap disables fault injection even at 100%.
                    let mut uncapped = FaultyEventLogStore::new(SimSeed(1), Percent::HUNDRED)
                        .with_max_consecutive_faults(0);
                    assert_eq!(uncapped.persist_accepted(&ev), Ok(()));
                    assert_eq!(uncapped.total_injected_faults(), 0);

                    // 100% fault rate with cap 1 fails first attempt and succeeds on immediate retry.
                    let mut flaky = FaultyEventLogStore::new(SimSeed(7), Percent::HUNDRED)
                        .with_max_consecutive_faults(1);
                    assert!(matches!(flaky.persist_accepted(&ev), Err(StoreError::Backend(_))));
                    assert!(flaky.inner().is_empty());
                    assert_eq!(flaky.injected_accepted_faults(), 1);
                    assert_eq!(flaky.persist_accepted(&ev), Ok(()));
                    assert_eq!(flaky.inner().accepted().len(), 1);

                    assert!(matches!(
                        flaky.persist_rejected(rej_id, "stale"),
                        Err(StoreError::Backend(_))
                    ));
                    assert_eq!(flaky.inner().rejected_reasons().len(), 0);
                    assert_eq!(flaky.injected_rejected_faults(), 1);
                    assert_eq!(flaky.total_injected_faults(), 2);
                    assert_eq!(flaky.persist_rejected(rej_id, "stale"), Ok(()));
                    assert_eq!(flaky.inner().rejected_reasons().len(), 1);
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn coordinator_preserves_store_parity_and_pending_reports_across_accepted_and_rejected_faults()
         {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let init = Context::try_new(vec!["goal".to_owned()]).ok();
            let checked = wf.zip(init).map(|(wf, init)| {
                let store = FaultyEventLogStore::new(SimSeed(9), Percent::HUNDRED)
                    .with_max_consecutive_faults(1);
                let mut worker = SimWorker::new(SimSeed(3), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst);
                let _ = worker.register_capability(
                    CapabilityId::const_new::<1>(),
                    CapabilityBehavior::ok("done"),
                );

                let capacity = Capacity::const_new::<2>();
                let mut coord = Coordinator::new(
                    store,
                    InMemoryPatternCatalog::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(capacity, CausalFifoRanker),
                    ContextStore::new(),
                );

                // First start_session fails transiently with zero state mutation; retry succeeds.
                let first_start = coord.start_session(
                    SessionId::const_new::<1>(),
                    wf.clone(),
                    init.clone(),
                    GuardTag::const_new::<1>(),
                );
                assert!(matches!(first_start, Err(RuntimeError::Store(StoreError::Backend(_)))));
                assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
                assert!(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            init,
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok()
                );
                assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));

                let mut cancel_requested = false;
                let mut store_errors = 0usize;
                let mut completed_ctx = Vec::new();
                for _ in 0..64 {
                    match coord.tick() {
                        Err(RuntimeError::Store(_)) => {
                            store_errors += 1;
                        }
                        Ok(TickOutcome::Completed(exit_tokens)) => {
                            assert_eq!(check_step_invariants(&coord.view(), capacity), Ok(()));
                            assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
                            completed_ctx = exit_tokens
                                .first()
                                .and_then(|tok| coord.contexts().get(*tok.data()))
                                .map_or_default(|c| c.items().to_vec());
                            break;
                        }
                        Ok(TickOutcome::Progressed(accepted)) => {
                            if matches!(accepted.payload(), Fact::JobRunning { .. })
                                && !cancel_requested
                            {
                                cancel_requested = true;
                                while let Err(RuntimeError::Store(_)) =
                                    coord.request_cancel(JobId::const_new::<1>())
                                {
                                    store_errors += 1;
                                    assert_eq!(
                                        check_store_parity(&coord.view(), coord.store()),
                                        Ok(())
                                    );
                                }
                            }
                        }
                        Ok(TickOutcome::ReportRefused { .. }) => {}
                        Ok(TickOutcome::Blocked { .. }) => {
                            let _ = coord.worker_mut().step_delivery();
                        }
                        other => {
                            assert!(other.is_ok(), "unexpected tick outcome: {other:?}");
                            break;
                        }
                    }
                    assert_eq!(check_step_invariants(&coord.view(), capacity), Ok(()));
                    assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
                }

                assert_eq!(completed_ctx, vec!["goal".to_owned(), "done".to_owned()]);
                assert!(store_errors > 0);
                assert!(coord.store().injected_accepted_faults() > 0);
                assert!(coord.store().injected_rejected_faults() > 0);
                let snapshot = coord.store().load_snapshot();
                assert!(snapshot.is_ok());
                if let Ok(snap) = snapshot {
                    assert_eq!(snap.rejected.len(), 1);
                    assert!(verify_replay_confluence(&snap, 55, 8).is_ok());
                }
            });
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_event_log::EventId;
    use symbiote_runtime::EventLogStore;

    use super::FaultyEventLogStore;
    use crate::fault::Percent;
    use crate::rng::SimSeed;

    mod faulty_event_log_store {
        use super::*;

        proptest! {
            #[test]
            fn retries_always_converge_within_consecutive_cap_and_are_deterministic(
                seed in any::<u64>(),
                raw_pct in 0u8..=100,
                cap in 0usize..=4,
            ) {
                if let Ok(pct) = Percent::try_new(raw_pct) {
                    let mut a = FaultyEventLogStore::new(SimSeed(seed), pct)
                        .with_max_consecutive_faults(cap);
                    let mut b = FaultyEventLogStore::new(SimSeed(seed), pct)
                        .with_max_consecutive_faults(cap);
                    for seq in 1u64..=8 {
                        if let Ok(id) = EventId::try_new(2, seq) {
                            let mut attempts_a = 0usize;
                            while a.persist_rejected(id, "refused").is_err() {
                                attempts_a += 1;
                                prop_assert!(attempts_a <= cap);
                            }
                            let mut attempts_b = 0usize;
                            while b.persist_rejected(id, "refused").is_err() {
                                attempts_b += 1;
                                prop_assert!(attempts_b <= cap);
                            }
                            prop_assert_eq!(attempts_a, attempts_b);
                        }
                    }
                    prop_assert_eq!(a, b);
                }
            }
        }
    }
}
