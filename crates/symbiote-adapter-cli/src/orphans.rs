//! Runs that nobody holds any more, but whose stop is not confirmed.
//!
//! The adapters for CLI tools and for HTTP give them to one pool. A thread there tries again to
//! end them, and drops one only when its stop is confirmed.

use core::time::Duration;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;

use symbiote_runtime::ClockPort;

use crate::runner::system_clock;
use crate::unwinding::without_unwinding;

const TRY_AGAIN_AFTER_MS: u64 = 10;

/// A run that nobody holds any more, but that may still go on.
pub trait Orphan: Send {
    /// Try to end it. Returns `true` only if nothing of it runs any more.
    fn try_confirm_stopped(&mut self) -> bool;
}

struct Queue {
    pending: VecDeque<Box<dyn Orphan>>,
    worker_running: bool,
}

struct OrphanPool {
    queue: Mutex<Queue>,
}

impl OrphanPool {
    const fn new() -> Self {
        Self { queue: Mutex::new(Queue { pending: VecDeque::new(), worker_running: false }) }
    }

    fn lock_queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Try each orphan once. Returns `true` if some are left.
    fn try_all(&self, worker_ends: bool) -> bool {
        let batch = core::mem::take(&mut self.lock_queue().pending);
        let mut remaining = VecDeque::new();
        for mut orphan in batch {
            // The orphan is injected. If it panics, it is kept, and the others get their turn.
            if without_unwinding(|| orphan.try_confirm_stopped()).unwrap_or(false) {
                let _dropped = without_unwinding(move || drop(orphan));
            } else {
                remaining.push_back(orphan);
            }
        }
        let mut queue = self.lock_queue();
        queue.pending.append(&mut remaining);
        let some_left = !queue.pending.is_empty();
        if worker_ends || !some_left {
            queue.worker_running = false;
        }
        some_left
    }

    fn run_worker(&self, clock: &impl ClockPort) {
        while self.try_all(false) {
            clock.sleep(Duration::from_millis(TRY_AGAIN_AFTER_MS));
        }
    }
}

static ORPHANS: LazyLock<Arc<OrphanPool>> = LazyLock::new(|| Arc::new(OrphanPool::new()));

/// Give a run to the pool of this process, which tries to end it until that is confirmed.
pub fn adopt_orphan(orphan: Box<dyn Orphan>) {
    adopt_with_spawner(&ORPHANS, orphan, system_clock(), &mut |task| {
        thread::Builder::new().name("symbiote-orphans".to_owned()).spawn(task).map(drop)
    });
}

fn adopt_with_spawner<Clk: ClockPort + 'static>(
    pool: &Arc<OrphanPool>,
    orphan: Box<dyn Orphan>,
    clock: Clk,
    spawn_worker: &mut dyn FnMut(Box<dyn FnOnce() + Send + 'static>) -> io::Result<()>,
) {
    {
        let mut queue = pool.lock_queue();
        queue.pending.push_back(orphan);
        if queue.worker_running {
            return;
        }
        queue.worker_running = true;
    }
    let worker_pool = Arc::clone(pool);
    if spawn_worker(Box::new(move || worker_pool.run_worker(&clock))).is_err() {
        // All orphans stay in the pool, and the next adoption starts a worker.
        let _ = pool.try_all(true);
    }
}

#[cfg(test)]
#[path = "../tests/unit/orphans.rs"]
mod tests;
