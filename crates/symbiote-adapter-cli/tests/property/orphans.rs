use core::time::Duration;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use proptest::prelude::*;
use symbiote_runtime::{
    BoundedResourceKind, ClockPort, ManualClock, SoftLimitCrossing, SoftLimitObserver,
};

use super::{
    FailedTries, LastStop, Next, Orphan, OrphanDrainStep, OrphanPool, RetryPause, Task,
    admits_new_run, adopt_orphan, are_too_many, observe_orphans,
};

struct ScriptedOrphan {
    remaining_failures: usize,
    panic_once: bool,
    needs_cleanup: bool,
    saw_many: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

impl Orphan for ScriptedOrphan {
    fn try_confirm_stopped(&mut self, failed: FailedTries) -> bool {
        if failed == FailedTries::Many {
            self.saw_many.store(true, Ordering::Release);
        }
        if self.panic_once {
            self.panic_once = false;
            std::panic::resume_unwind(Box::new("orphan-panic"));
        }
        if self.remaining_failures > 0 {
            self.remaining_failures -= 1;
            false
        } else {
            true
        }
    }

    fn needs_cleanup(&self) -> bool {
        self.needs_cleanup
    }
}

impl Drop for ScriptedOrphan {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

struct DefaultCleanupOrphan;

impl Orphan for DefaultCleanupOrphan {
    fn try_confirm_stopped(&mut self, _failed: FailedTries) -> bool {
        true
    }
}

struct NotifyingOrphan(Option<std::sync::mpsc::SyncSender<()>>);

impl Orphan for NotifyingOrphan {
    fn try_confirm_stopped(&mut self, _failed: FailedTries) -> bool {
        true
    }
}

impl Drop for NotifyingOrphan {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Default)]
struct RecordingObserver {
    warnings: usize,
}

impl SoftLimitObserver for RecordingObserver {
    fn observe_soft_limit(&mut self, _crossing: SoftLimitCrossing) {
        self.warnings += 1;
    }
}

mod orphan_pool_contracts {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn retry_pause_last_stop_and_orphan_pool_enforce_backoff_admission_and_drain_invariants(
            extra_failures in 1usize..=4,
            orphan_count_check in 0usize..=40,
        ) {
            // 1. RetryPause exponential backoff saturates at LONGEST_PAUSE_MS and flips to FailedTries::Many.
            let mut pause = RetryPause::first();
            prop_assert_eq!(pause.failed_tries(), FailedTries::Few);
            for _ in 0..20 {
                let next = pause.next();
                prop_assert!(next.as_millis() >= pause.as_millis());
                pause = next;
            }
            prop_assert_eq!(pause.failed_tries(), FailedTries::Many);

            let ceiling = BoundedResourceKind::UnconfirmedRuns.hard_ceiling() as usize;
            prop_assert_eq!(are_too_many(orphan_count_check), orphan_count_check >= ceiling);

            // 2. LastStop accessors, drop_stopped, non-cleanup drop, and global cleanup drop + admits_new_run + observe_orphans.
            let dropped_flag = Arc::new(AtomicBool::new(false));
            let mut ls_stopped = LastStop::new(Some(ScriptedOrphan {
                remaining_failures: 0,
                panic_once: false,
                needs_cleanup: false,
                saw_many: Arc::new(AtomicBool::new(false)),
                dropped: Arc::clone(&dropped_flag),
            }));
            prop_assert!(ls_stopped.as_ref().is_some());
            prop_assert!(ls_stopped.as_mut().is_some());
            ls_stopped.drop_stopped();
            prop_assert!(ls_stopped.as_ref().is_none());
            prop_assert!(dropped_flag.load(Ordering::Acquire));

            let dropped_noclean = Arc::new(AtomicBool::new(false));
            drop(LastStop::new(Some(ScriptedOrphan {
                remaining_failures: 0,
                panic_once: false,
                needs_cleanup: false,
                saw_many: Arc::new(AtomicBool::new(false)),
                dropped: Arc::clone(&dropped_noclean),
            })));
            prop_assert!(dropped_noclean.load(Ordering::Acquire));

            // Same concrete LastStop<ScriptedOrphan> with needs_cleanup == true and with None!
            drop(LastStop::new(Some(ScriptedOrphan {
                remaining_failures: 0,
                panic_once: false,
                needs_cleanup: true,
                saw_many: Arc::new(AtomicBool::new(false)),
                dropped: Arc::new(AtomicBool::new(false)),
            })));
            drop(LastStop::<ScriptedOrphan>::new(None));

            // Default needs_cleanup() == true -> hands off to global ORPHANS pool which immediately confirms stopped.
            let (global_tx, global_rx) = std::sync::mpsc::sync_channel::<()>(1);
            drop(LastStop::new(Some(DefaultCleanupOrphan)));
            adopt_orphan(Box::new(NotifyingOrphan(Some(global_tx))));
            prop_assert_eq!(global_rx.recv_timeout(Duration::from_secs(5)), Ok(()));
            let _ = admits_new_run();
            let mut global_obs = RecordingObserver::default();
            observe_orphans(&mut global_obs);

            // 3. Deterministic OrphanPool<Arc<ManualClock>>: new, clock, wait, adopt_inline, drain_step, drain_until_empty, observe, next, try_to_end, adopt, keep_worker, admits_new_run, run_worker!
            let clock = Arc::new(ManualClock::new());
            let pool = OrphanPool::new(Arc::clone(&clock));
            let _ = pool.clock();
            let _ = pool.wait();
            prop_assert_eq!(pool.orphan_count(), 0);
            prop_assert!(pool.admits_new_run_inline());
            prop_assert_eq!(pool.drain_step(), OrphanDrainStep::Empty);
            prop_assert!(pool.drain_until_empty(4));

            // Adopt an orphan that panics once, then fails enough times to reach FailedTries::Many, then succeeds!
            let saw_many = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            pool.adopt_inline(Box::new(ScriptedOrphan {
                remaining_failures: 12 + extra_failures,
                panic_once: true,
                needs_cleanup: true,
                saw_many: Arc::clone(&saw_many),
                dropped: Arc::clone(&dropped),
            }));
            prop_assert_eq!(pool.orphan_count(), 1);
            // Too few steps leaves orphan in queue (drain_until_empty returns false).
            prop_assert!(!pool.drain_until_empty(1));
            // Drain step when next due is in the future returns Waited.
            let waited = pool.drain_step();
            prop_assert!(matches!(waited, OrphanDrainStep::Waited(d) if d <= Duration::from_millis(100)));
            // Drive to completion; ClockDrainWait advances ManualClock on every wait!
            prop_assert!(pool.drain_until_empty(4_000));
            prop_assert!(saw_many.load(Ordering::Acquire));
            prop_assert!(dropped.load(Ordering::Acquire));
            prop_assert_eq!(pool.orphan_count(), 0);

            // Exercise test-only next() + try_to_end() directly as well as keep_worker failure/success/running/empty and run_worker!
            pool.adopt_inline(Box::new(DefaultCleanupOrphan));
            if let Next::Try(kept) = pool.next() {
                pool.try_to_end(kept);
            }
            prop_assert!(matches!(pool.next(), Next::Nothing));

            // keep_worker on empty pool is a no-op; on non-empty pool with failing start_worker resets worker_running;
            // on non-empty pool with succeeding inline runner runs run_worker to Empty!
            let starts = AtomicUsize::new(0);
            let admitted_empty = pool.admits_new_run(&mut |_task| {
                starts.fetch_add(1, Ordering::AcqRel);
                Ok(())
            });
            prop_assert!(admitted_empty);
            prop_assert_eq!(starts.load(Ordering::Acquire), 0);

            pool.adopt(Box::new(DefaultCleanupOrphan), &mut |_task| {
                Err(io::Error::other("spawn failed"))
            });
            prop_assert_eq!(pool.orphan_count(), 1);

            // Second adopt while worker_running is simulated: start_worker captures the task!
            let mut deferred: Option<Task> = None;
            let admitted_first = pool.admits_new_run(&mut |task| {
                deferred = Some(task);
                Ok(())
            });
            prop_assert!(admitted_first);
            // Calling admits_new_run again while worker_running == true does not spawn a second worker!
            let admitted_second = pool.admits_new_run(&mut |_task| {
                starts.fetch_add(1, Ordering::AcqRel);
                Ok(())
            });
            prop_assert!(admitted_second);
            prop_assert_eq!(starts.load(Ordering::Acquire), 0);
            if let Some(task) = deferred {
                task();
            }
            prop_assert_eq!(pool.orphan_count(), 0);

            // Observe peak occupancy on pool.
            let mut obs = RecordingObserver::default();
            pool.observe(&mut obs);
            let _ = clock.now();
        }
    }
}
