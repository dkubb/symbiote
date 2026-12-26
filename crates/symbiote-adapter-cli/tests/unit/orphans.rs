#![expect(
    clippy::disallowed_methods,
    reason = "tests exercise real OS clocks, threads, or subprocess fixtures"
)]

use core::num::NonZeroU16;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use symbiote_runtime::{
    BoundedResourceKind, ClockPort as _, DrainWaitKind, ManualClock, ManualDrainWait,
    RecordingSoftLimitObserver, SoftLimitCrossing,
};

use super::{FailedTries, LastStop, Next, Orphan, OrphanDrainStep, OrphanPool, Task};

type Pool = Arc<OrphanPool<Arc<ManualClock>>>;

const SOFT: usize = 1_024;
const HARD: usize = 2_048;

/// What a test sees of an orphan.
#[derive(Debug, Default)]
struct Seen {
    tries_at: Mutex<Vec<u64>>,
    /// How many tries were told that many had failed before.
    told_many: AtomicUsize,
    drops: AtomicUsize,
}

impl Seen {
    fn tries_at(&self) -> Vec<u64> {
        self.tries_at.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn tries(&self) -> usize {
        self.tries_at().len()
    }

    fn drops(&self) -> usize {
        self.drops.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Panics {
    Never,
    WhenTried,
    WhenDropped,
}

/// An orphan whose stop is confirmed at the nth try.
struct Scripted {
    clock: Arc<ManualClock>,
    seen: Arc<Seen>,
    stops_at: usize,
    panics: Panics,
}

impl Orphan for Scripted {
    fn try_confirm_stopped(&mut self, failed: FailedTries) -> bool {
        if failed == FailedTries::Many {
            let _ = self.seen.told_many.fetch_add(1, Ordering::AcqRel);
        }
        if let Ok(mut tries) = self.seen.tries_at.lock() {
            tries.push(self.clock.now().as_millis());
        }
        if self.panics == Panics::WhenTried {
            resume_unwind(Box::new("planted panic of an orphan"));
        }
        self.seen.tries() >= self.stops_at
    }
}

impl Drop for Scripted {
    fn drop(&mut self) {
        let _ = self.seen.drops.fetch_add(1, Ordering::AcqRel);
        if self.panics == Panics::WhenDropped {
            resume_unwind(Box::new("planted panic of a destructor"));
        }
    }
}

fn pool() -> Pool {
    OrphanPool::new(Arc::new(ManualClock::new()))
}

fn scripted(pool: &Pool, stops_at: usize, panics: Panics) -> (Box<dyn Orphan>, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let clock = Arc::clone(&pool.clock);
    (Box::new(Scripted { clock, seen: Arc::clone(&seen), stops_at, panics }), seen)
}

/// Keep the worker in `tasks`, so that the test decides when it runs.
fn adopt(pool: &Pool, stops_at: usize, panics: Panics, tasks: &mut Vec<Task>) -> Arc<Seen> {
    let (orphan, seen) = scripted(pool, stops_at, panics);
    pool.adopt(orphan, &mut |task| {
        tasks.push(task);
        Ok(())
    });
    seen
}

fn orphans(pool: &Pool) -> usize {
    pool.lock_queue().orphans()
}

/// Do what the worker does, for as long as the clock stands still.
fn try_all_that_are_due(pool: &Pool) {
    for _ in 0..=orphans(pool) {
        let Next::Try(kept) = pool.next() else {
            return;
        };
        pool.try_to_end(kept);
    }
    let more = matches!(pool.next(), Next::Try(_));
    assert!(!more, "an orphan is tried again without a pause");
}

fn no_thread(_: Task) -> io::Result<()> {
    Err(io::ErrorKind::WouldBlock.into())
}

#[test]
fn pause_doubles_after_each_try_up_to_ten_seconds() {
    let pool = pool();
    let mut tasks = Vec::new();
    let seen = adopt(&pool, 14, Panics::Never, &mut tasks);
    tasks.drain(..).for_each(|task| task());
    let tries = seen.tries_at();
    let pauses: Vec<u64> = tries.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert_eq!(
        pauses,
        [10, 20, 40, 80, 160, 320, 640, 1_280, 2_560, 5_120, 10_000, 10_000, 10_000]
    );
    assert_eq!((tries.first(), seen.drops(), orphans(&pool)), (Some(&0), 1, 0));
    // The first ten of the 14 tries were normal ones.
    assert_eq!(seen.told_many.load(Ordering::Acquire), 4);
}

#[test]
fn new_orphan_is_tried_soon_though_an_old_one_has_a_long_pause() {
    let pool = pool();
    let mut tasks = Vec::new();
    let old = adopt(&pool, usize::MAX, Panics::Never, &mut tasks);
    // Enough steps for 12 tries with their pauses, of at most 100 ms each.
    for _ in 0..1_000 {
        if old.tries() == 12 {
            break;
        }
        match pool.next() {
            Next::Try(kept) => pool.try_to_end(kept),
            Next::Wait(pause) => pool.clock.sleep(pause),
            Next::Nothing => break,
        }
    }
    assert_eq!(old.tries(), 12);
    let Next::Wait(pause) = pool.next() else {
        return assert_eq!(orphans(&pool), 0, "the old one has a pause");
    };
    assert_eq!(pause.as_millis(), 100);
    let new = adopt(&pool, 1, Panics::Never, &mut tasks);
    try_all_that_are_due(&pool);
    assert_eq!((old.tries(), new.tries(), new.drops()), (12, 1, 1));
}

#[test]
fn orphan_that_has_been_due_the_longest_is_tried_first() {
    let pool = pool();
    let mut tasks = Vec::new();
    let waits = adopt(&pool, 2, Panics::Never, &mut tasks);
    try_all_that_are_due(&pool);
    // It is due again at 10 ms. The other one is adopted later and is due at once.
    let _ = pool.clock.advance_millis(1);
    let new = adopt(&pool, 1, Panics::Never, &mut tasks);
    let _ = pool.clock.advance_millis(10);
    if let Next::Try(kept) = pool.next() {
        assert_eq!(orphans(&pool), 2, "the one that is tried counts");
        pool.try_to_end(kept);
    }
    assert_eq!((waits.tries(), new.tries(), orphans(&pool)), (1, 1, 1));
}

#[test]
fn orphans_stay_without_a_thread_and_the_next_adoption_or_run_starts_one() {
    for by_a_run in [false, true] {
        let pool = pool();
        let (orphan, first) = scripted(&pool, 3, Panics::Never);
        pool.adopt(orphan, &mut no_thread);
        assert_eq!((orphans(&pool), first.drops()), (1, 0));
        let mut tasks = Vec::new();
        if by_a_run {
            assert!(pool.admits_new_run(&mut |task| {
                tasks.push(task);
                Ok(())
            }));
        } else {
            let _seen = adopt(&pool, 2, Panics::Never, &mut tasks);
        }
        assert_eq!(tasks.len(), 1);
        tasks.drain(..).for_each(|task| task());
        assert_eq!((first.drops(), orphans(&pool)), (1, 0));
    }
}

#[test]
fn second_orphan_starts_no_second_worker_and_a_later_one_starts_a_new_one() {
    let pool = pool();
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let _seen = adopt(&pool, 1, Panics::Never, &mut tasks);
    }
    assert_eq!((tasks.len(), orphans(&pool)), (1, 2));
    tasks.drain(..).for_each(|task| task());
    assert_eq!(orphans(&pool), 0);
    // Nobody needs a worker now, so a run starts none.
    assert!(pool.admits_new_run(&mut no_thread));
    assert!(!pool.lock_queue().worker_running);
    let _seen = adopt(&pool, 1, Panics::Never, &mut tasks);
    assert_eq!(tasks.len(), 1);
}

#[test]
fn panic_of_one_orphan_keeps_it_and_does_not_lose_the_others_of_the_round() {
    let pool = pool();
    let mut tasks = Vec::new();
    let panics = adopt(&pool, 1, Panics::WhenTried, &mut tasks);
    let stops = adopt(&pool, 1, Panics::Never, &mut tasks);
    let runs = adopt(&pool, 3, Panics::Never, &mut tasks);
    try_all_that_are_due(&pool);
    let _ = pool.clock.advance_millis(10);
    try_all_that_are_due(&pool);
    assert_eq!((panics.tries(), panics.drops()), (2, 0));
    assert_eq!((stops.tries(), stops.drops()), (1, 1));
    assert_eq!((runs.tries(), runs.drops()), (2, 0));
    assert_eq!(orphans(&pool), 2);
}

#[test]
fn panic_in_the_destructor_of_a_stopped_orphan_does_not_stop_the_worker() {
    let pool = pool();
    let mut tasks = Vec::new();
    let panics = adopt(&pool, 1, Panics::WhenDropped, &mut tasks);
    let stops = adopt(&pool, 1, Panics::Never, &mut tasks);
    tasks.drain(..).for_each(|task| task());
    assert_eq!((panics.drops(), stops.tries(), stops.drops()), (1, 1, 1));
    assert_eq!(orphans(&pool), 0);
    assert!(!pool.lock_queue().worker_running);
}

#[test]
fn new_runs_are_refused_at_the_hard_limit_until_one_orphan_has_ended() {
    let pool = pool();
    let mut tasks = Vec::new();
    for _ in 1..HARD {
        let _seen = adopt(&pool, 2, Panics::Never, &mut tasks);
    }
    assert!(pool.admits_new_run(&mut no_thread));
    let last = adopt(&pool, 2, Panics::Never, &mut tasks);
    assert!(!pool.admits_new_run(&mut no_thread));
    // All of them still run, and none is given up.
    try_all_that_are_due(&pool);
    assert_eq!((orphans(&pool), last.drops()), (HARD, 0));
    assert!(!pool.admits_new_run(&mut no_thread));

    let _ = pool.clock.advance_millis(10);
    if let Next::Try(kept) = pool.next() {
        assert!(!pool.admits_new_run(&mut no_thread), "its end isn't confirmed yet");
        pool.try_to_end(kept);
    }
    assert_eq!(orphans(&pool), HARD - 1);
    assert!(pool.admits_new_run(&mut no_thread));
}

#[test]
fn most_orphans_are_reported_above_the_soft_limit_also_when_they_have_ended() {
    let pool = pool();
    let reported = || {
        let mut observer = RecordingSoftLimitObserver::new();
        pool.observe(&mut observer);
        observer.get(BoundedResourceKind::UnconfirmedRuns).map(SoftLimitCrossing::observed)
    };
    let mut tasks = Vec::new();
    for _ in 0..SOFT {
        let _seen = adopt(&pool, 1, Panics::Never, &mut tasks);
    }
    assert_eq!(reported(), None);
    let _seen = adopt(&pool, 1, Panics::Never, &mut tasks);
    assert_eq!(reported(), Some(1_025));
    tasks.drain(..).for_each(|task| task());
    assert_eq!((orphans(&pool), reported()), (0, Some(1_025)));
    let _later = adopt(&pool, 1, Panics::Never, &mut tasks);
    assert_eq!((orphans(&pool), reported()), (1, Some(1_025)));
    // Runs that had started before can leave more than the hard limit.
    for _ in 0..HARD {
        let _seen = adopt(&pool, 1, Panics::Never, &mut tasks);
    }
    assert_eq!((orphans(&pool), reported()), (HARD + 1, Some(2_048)));
}

/// The soft limit is what all jobs of one session can leave.
#[test]
fn limits_follow_from_the_most_jobs_of_one_session() {
    let jobs = |most: u16| {
        NonZeroU16::new(most).map(|most| symbiote_scheduler::Capacity::try_new(most).is_ok())
    };
    assert_eq!((jobs(1_024), jobs(1_025)), (Some(true), Some(false)));
    let kind = BoundedResourceKind::UnconfirmedRuns;
    assert_eq!((kind.expected_worst_case(), kind.hard_ceiling()), (1_024, 2 * 1_024));
}

/// A handle that counts what is done with it.
struct Handle {
    needs_cleanup: fn() -> bool,
    tries: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
}

impl Orphan for Handle {
    fn try_confirm_stopped(&mut self, _: FailedTries) -> bool {
        let _ = self.tries.fetch_add(1, Ordering::AcqRel);
        true
    }

    fn needs_cleanup(&self) -> bool {
        (self.needs_cleanup)()
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.drops.fetch_add(1, Ordering::AcqRel);
        resume_unwind(Box::new("planted panic of a destructor"));
    }
}

/// If the handle can't say whether its run still needs cleanup, it is treated as if it does.
#[test]
fn last_handle_goes_to_the_pool_unless_its_run_has_stopped() {
    let panics = || resume_unwind(Box::new("planted panic of a question"));
    for (needs_cleanup, has_stopped, expected_tries) in [
        ((|| true) as fn() -> bool, false, 1),
        (panics, false, 1),
        (|| false, false, 0),
        (|| true, true, 0),
    ] {
        let (tries, drops) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let handle = Handle { needs_cleanup, tries: Arc::clone(&tries), drops: Arc::clone(&drops) };
        let mut last = LastStop::new(Some(handle));
        let dropped = catch_unwind(AssertUnwindSafe(move || {
            if has_stopped {
                last.drop_stopped();
            }
            drop(last);
        }));
        assert!(dropped.is_ok());
        let started = Instant::now();
        while drops.load(Ordering::Acquire) == 0 {
            assert!(started.elapsed() < Duration::from_secs(10), "the handle is never dropped");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(tries.load(Ordering::Acquire), expected_tries);
    }
}

#[test]
fn inline_pool_drives_exponential_backoff_through_drain_wait_port_without_threads() {
    let clock = Arc::new(ManualClock::new());
    let wait = Arc::new(ManualDrainWait::new(Arc::clone(&clock)));
    let pool = OrphanPool::with_clock_and_wait(Arc::clone(&clock), Arc::clone(&wait));
    assert_eq!(pool.orphan_count(), 0);
    assert!(pool.admits_new_run_inline());
    assert_eq!(pool.drain_step(), OrphanDrainStep::Empty);
    assert!(pool.drain_until_empty(0));
    assert_eq!(pool.clock().now().as_millis(), 0);
    assert_eq!(pool.wait().total_wait_count(), 0);

    let seen = Arc::new(Seen::default());
    pool.adopt_inline(Box::new(Scripted {
        clock: Arc::clone(&clock),
        seen: Arc::clone(&seen),
        stops_at: 12,
        panics: Panics::Never,
    }));
    assert_eq!(pool.orphan_count(), 1);
    assert_eq!(pool.drain_step(), OrphanDrainStep::Tried);
    assert_eq!(pool.drain_step(), OrphanDrainStep::Waited(Duration::from_millis(10)));
    assert!(!pool.drain_until_empty(1));
    assert!(pool.drain_until_empty(1_000));
    assert_eq!(pool.orphan_count(), 0);
    assert_eq!(seen.tries(), 12);
    assert_eq!(seen.drops(), 1);
    assert_eq!(seen.told_many.load(Ordering::Acquire), 2);
    assert!(wait.wait_count(DrainWaitKind::OrphanCleanup) > 10);
    assert_eq!(wait.wait_count(DrainWaitKind::BlockedPoll), 0);
    assert_eq!(wait.wait_count(DrainWaitKind::WorkerDrain), 0);
    assert_eq!(clock.now().as_millis(), wait.total_waited_millis());
}

#[test]
fn observe_orphans_delegates_to_global_pool_soft_limit_observer() {
    use symbiote_runtime::{SoftLimitCrossing, SoftLimitObserver};

    struct CountObserver(usize);
    impl SoftLimitObserver for CountObserver {
        fn observe_soft_limit(&mut self, _event: SoftLimitCrossing) {
            self.0 += 1;
        }
    }
    struct DefaultOrphan;
    impl super::Orphan for DefaultOrphan {
        fn try_confirm_stopped(&mut self, _failed: super::FailedTries) -> bool {
            true
        }
    }

    let mut observer = CountObserver(0);
    super::observe_orphans(&mut observer);
    assert!(observer.0 <= 1);
    assert!(super::Orphan::needs_cleanup(&DefaultOrphan));
}
