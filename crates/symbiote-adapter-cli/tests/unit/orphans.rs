use std::io;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use symbiote_runtime::ManualClock;

use super::{Orphan, OrphanPool, adopt_with_spawner};

/// What a test sees of an orphan.
#[derive(Debug, Default)]
struct Seen {
    tries: AtomicUsize,
    drops: AtomicUsize,
}

impl Seen {
    fn tries(&self) -> usize {
        self.tries.load(Ordering::Acquire)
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
    seen: Arc<Seen>,
    stops_at: usize,
    panics: Panics,
}

impl Orphan for Scripted {
    fn try_confirm_stopped(&mut self) -> bool {
        let tries = self.seen.tries.fetch_add(1, Ordering::AcqRel) + 1;
        if self.panics == Panics::WhenTried {
            resume_unwind(Box::new("planted panic of an orphan"));
        }
        tries >= self.stops_at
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

fn scripted(stops_at: usize, panics: Panics) -> (Box<dyn Orphan>, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    (Box::new(Scripted { seen: Arc::clone(&seen), stops_at, panics }), seen)
}

fn pending(pool: &OrphanPool) -> usize {
    pool.lock_queue().pending.len()
}

type Task = Box<dyn FnOnce() + Send + 'static>;

#[test]
fn orphan_stays_when_no_thread_can_start_and_the_next_adoption_ends_both() {
    let pool = Arc::new(OrphanPool::new());
    let clock = Arc::new(ManualClock::new());
    let (first, first_seen) = scripted(3, Panics::Never);
    adopt_with_spawner(&pool, first, Arc::clone(&clock), &mut |_| {
        Err(io::ErrorKind::WouldBlock.into())
    });
    assert_eq!((pending(&pool), first_seen.tries(), first_seen.drops()), (1, 1, 0));

    let (second, second_seen) = scripted(2, Panics::Never);
    adopt_with_spawner(&pool, second, Arc::clone(&clock), &mut |task| {
        task();
        Ok(())
    });
    assert_eq!((first_seen.tries(), first_seen.drops()), (3, 1));
    assert_eq!((second_seen.tries(), second_seen.drops()), (2, 1));
    assert_eq!(pending(&pool), 0);
    assert_eq!(clock.sleep_count(), 1);
}

#[test]
fn second_orphan_starts_no_second_worker_and_a_later_one_starts_a_new_one() {
    let pool = Arc::new(OrphanPool::new());
    let clock = Arc::new(ManualClock::new());
    let mut tasks: Vec<Task> = Vec::new();
    for _ in 0..2 {
        let (orphan, _) = scripted(1, Panics::Never);
        adopt_with_spawner(&pool, orphan, Arc::clone(&clock), &mut |task| {
            tasks.push(task);
            Ok(())
        });
    }
    assert_eq!((tasks.len(), pending(&pool)), (1, 2));
    tasks.drain(..).for_each(|task| task());
    assert_eq!(pending(&pool), 0);

    let (orphan, _) = scripted(1, Panics::Never);
    adopt_with_spawner(&pool, orphan, clock, &mut |task| {
        tasks.push(task);
        Ok(())
    });
    assert_eq!(tasks.len(), 1);
}

#[test]
fn panic_of_one_orphan_keeps_it_and_does_not_lose_the_others_of_the_round() {
    let pool = OrphanPool::new();
    let (panics, panics_seen) = scripted(1, Panics::WhenTried);
    let (stops, stops_seen) = scripted(1, Panics::Never);
    let (runs, runs_seen) = scripted(3, Panics::Never);
    pool.lock_queue().pending.extend([panics, stops, runs]);
    for _ in 0..2 {
        assert!(pool.try_all(false));
    }
    assert_eq!((panics_seen.tries(), panics_seen.drops()), (2, 0));
    assert_eq!((stops_seen.tries(), stops_seen.drops()), (1, 1));
    assert_eq!((runs_seen.tries(), runs_seen.drops()), (2, 0));
    assert_eq!(pending(&pool), 2);
}

#[test]
fn panic_in_the_destructor_of_a_stopped_orphan_does_not_stop_the_worker() {
    let pool = OrphanPool::new();
    let (panics, panics_seen) = scripted(1, Panics::WhenDropped);
    let (stops, stops_seen) = scripted(1, Panics::Never);
    {
        let mut queue = pool.lock_queue();
        queue.pending.extend([panics, stops]);
        queue.worker_running = true;
    }
    assert!(!pool.try_all(false));
    assert_eq!((panics_seen.drops(), stops_seen.tries(), stops_seen.drops()), (1, 1, 1));
    assert!(!pool.lock_queue().worker_running);
}
