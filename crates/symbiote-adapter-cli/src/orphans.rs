//! Runs that nobody holds any more, but whose stop is not confirmed.
//!
//! The adapters for CLI tools and for HTTP give them to one pool. A thread there tries again to
//! end them, and drops one only when its stop is confirmed. The pause between two tries of an
//! orphan grows up to a limit. No orphan is ever given up. Instead, no new run is started while
//! there are too many of them.

use core::time::Duration;
use std::io;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;

use symbiote_runtime::{
    BoundedResourceKind, ClockDrainWait, ClockPort, DrainWaitKind, DrainWaitPort, MonotonicInstant,
    SoftLimitObserver, SystemClock, observe_resource_soft_limit,
};

use crate::runner::system_clock;
use crate::unwinding::without_unwinding;

/// The longest sleep of the worker, because a new orphan is due at once.
const LOOK_EVERY_MS: u64 = 100;

verin::verus! {
    /// The pause after the first try that failed.
    const FIRST_PAUSE_MS: u64 = 10;

    /// The longest pause between two tries.
    const LONGEST_PAUSE_MS: u64 = 10_000;

    /// How often an orphan was tried without success.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FailedTries {
        /// Another try can still end it in the normal way.
        Few,
        /// So often that more tries won't help.
        Many,
    }

    /// The pause after the next try of an orphan that fails.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct RetryPause(u64);

    impl RetryPause {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            FIRST_PAUSE_MS <= self.0 <= LONGEST_PAUSE_MS
        }

        closed spec fn spec_millis(self) -> u64 {
            self.0
        }

        const fn first() -> (out: Self)
            ensures
                out.spec_millis() == FIRST_PAUSE_MS,
        {
            Self(FIRST_PAUSE_MS)
        }

        /// Twice as long, up to the longest pause.
        const fn next(self) -> (out: Self)
            ensures
                self.spec_millis() * 2 <= LONGEST_PAUSE_MS ==> out.spec_millis()
                    == self.spec_millis() * 2,
                self.spec_millis() * 2 > LONGEST_PAUSE_MS ==> out.spec_millis() == LONGEST_PAUSE_MS,
                out.spec_millis() >= self.spec_millis(),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let twice = self.0 * 2;
            Self(if twice > LONGEST_PAUSE_MS { LONGEST_PAUSE_MS } else { twice })
        }

        /// The pause grows with each try that fails. Once it is the longest, there were many.
        const fn failed_tries(self) -> (out: FailedTries)
            ensures
                out is Many <==> self.spec_millis() == LONGEST_PAUSE_MS,
        {
            if self.0 == LONGEST_PAUSE_MS { FailedTries::Many } else { FailedTries::Few }
        }

        const fn as_millis(self) -> (out: u64)
            ensures
                out == self.spec_millis(),
                FIRST_PAUSE_MS <= out <= LONGEST_PAUSE_MS,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.0
        }
    }

    /// Return `true` if no new run may start while there are so many orphans.
    const fn are_too_many(orphans: usize) -> (out: bool)
        ensures
            out <==> orphans >= BoundedResourceKind::UnconfirmedRuns.spec_hard_ceiling(),
    {
        orphans >= BoundedResourceKind::UnconfirmedRuns.hard_ceiling() as usize
    }
}

/// A run that nobody holds any more, but that may still go on.
pub trait Orphan: Send {
    /// Try to end it. Returns `true` only if its own status then says that nothing of it runs any
    /// more. An attempt that returned without an error is not enough.
    ///
    /// After [`FailedTries::Many`] it must ask in the way that is meant for exhausted kills. Some
    /// runs can only be confirmed in that way.
    fn try_confirm_stopped(&mut self, failed: FailedTries) -> bool;

    /// Return `false` if it may simply be dropped, as a simulated run that has no real process.
    fn needs_cleanup(&self) -> bool {
        true
    }
}

/// The only stop handle of a run that may still go on.
///
/// If it is dropped before its run has stopped, the handle goes to the pool. So it can't get lost,
/// such as in a channel that nobody reads any more, or in a worker that is dropped.
#[derive(Debug)]
pub struct LastStop<H: Orphan + 'static>(Option<H>);

impl<H: Orphan + 'static> LastStop<H> {
    /// Hold `stop`, if the run left one.
    pub const fn new(stop: Option<H>) -> Self {
        Self(stop)
    }

    /// Borrow the handle to ask it.
    pub const fn as_ref(&self) -> Option<&H> {
        self.0.as_ref()
    }

    /// Borrow the handle to use it.
    pub const fn as_mut(&mut self) -> Option<&mut H> {
        self.0.as_mut()
    }

    /// Drop the handle, because its run has stopped.
    pub fn drop_stopped(&mut self) {
        let stop = self.0.take();
        // The run has stopped, also if the injected destructor panics.
        let _dropped = without_unwinding(move || drop(stop));
    }
}

impl<H: Orphan + 'static> Drop for LastStop<H> {
    fn drop(&mut self) {
        // The handle is injected, and this may run while a panic unwinds.
        if let Some(stop) = self.0.take() {
            if without_unwinding(|| stop.needs_cleanup()).unwrap_or(true) {
                adopt_orphan(Box::new(stop));
            } else {
                let _dropped = without_unwinding(move || drop(stop));
            }
        }
    }
}

struct Kept {
    orphan: Box<dyn Orphan>,
    due: MonotonicInstant,
    pause: RetryPause,
}

#[derive(Default)]
struct Queue {
    waiting: Vec<Kept>,
    /// The worker has one orphan in its hands, which is not in `waiting`.
    one_is_tried: bool,
    worker_running: bool,
    /// The most orphans that there were at any time.
    peak: usize,
}

impl Queue {
    fn orphans(&self) -> usize {
        self.waiting.len() + usize::from(self.one_is_tried)
    }
}

/// Result of one deterministic inline step on [`OrphanPool::drain_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrphanDrainStep {
    /// Tried one due orphan once.
    Tried,
    /// No orphan was due yet; waited `Duration` via [`DrainWaitPort`].
    Waited(Duration),
    /// Queue is empty and zero orphans remain.
    Empty,
}

/// What the worker does next.
enum Next {
    Try(Kept),
    Wait(Duration),
    Nothing,
}

type Task = Box<dyn FnOnce() + Send + 'static>;
type StartWorker<'a> = &'a mut dyn FnMut(Task) -> io::Result<()>;

fn lock_queue(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue.lock().unwrap_or_else(PoisonError::into_inner)
}

fn push_orphan_dyn(queue_lock: &Mutex<Queue>, clock: &dyn ClockPort, orphan: Box<dyn Orphan>) {
    let due = clock.now();
    let mut queue = lock_queue(queue_lock);
    queue.waiting.push(Kept { orphan, due, pause: RetryPause::first() });
    queue.peak = queue.peak.max(queue.orphans());
}

fn next_orphan_dyn(queue_lock: &Mutex<Queue>, clock: &dyn ClockPort) -> Next {
    let now = clock.now();
    let mut queue = lock_queue(queue_lock);
    let first = queue.waiting.iter().enumerate().min_by_key(|(_, kept)| kept.due);
    let Some((at, due)) = first.map(|(at, kept)| (at, kept.due)) else {
        queue.worker_running = false;
        return Next::Nothing;
    };
    if now.has_reached(due) {
        queue.one_is_tried = true;
        return Next::Try(queue.waiting.swap_remove(at));
    }
    let pause = due.saturating_duration_since(now).min(LOOK_EVERY_MS);
    Next::Wait(Duration::from_millis(pause))
}

fn try_to_end_dyn(queue_lock: &Mutex<Queue>, clock: &dyn ClockPort, mut kept: Kept) {
    // The orphan is injected. If it panics, it is kept, and the others get their turn.
    let failed = kept.pause.failed_tries();
    let ended = without_unwinding(|| kept.orphan.try_confirm_stopped(failed)).unwrap_or(false);
    if ended {
        let _dropped = without_unwinding(move || drop(kept));
        lock_queue(queue_lock).one_is_tried = false;
        return;
    }
    kept.due = clock.now().saturating_add_millis(kept.pause.as_millis());
    kept.pause = kept.pause.next();
    let mut queue = lock_queue(queue_lock);
    queue.waiting.push(kept);
    queue.one_is_tried = false;
}

fn drain_step_dyn(
    queue_lock: &Mutex<Queue>,
    clock: &dyn ClockPort,
    wait: &dyn DrainWaitPort,
) -> OrphanDrainStep {
    match next_orphan_dyn(queue_lock, clock) {
        Next::Try(kept) => {
            try_to_end_dyn(queue_lock, clock, kept);
            OrphanDrainStep::Tried
        }
        Next::Wait(pause) => {
            wait.wait(DrainWaitKind::OrphanCleanup, pause);
            OrphanDrainStep::Waited(pause)
        }
        Next::Nothing => OrphanDrainStep::Empty,
    }
}

fn drain_until_empty_dyn(
    queue_lock: &Mutex<Queue>,
    clock: &dyn ClockPort,
    wait: &dyn DrainWaitPort,
    max_steps: usize,
) -> bool {
    for _ in 0..max_steps {
        if drain_step_dyn(queue_lock, clock, wait) == OrphanDrainStep::Empty {
            return true;
        }
    }
    lock_queue(queue_lock).orphans() == 0
}

fn observe_queue_dyn(queue_lock: &Mutex<Queue>, observer: &mut dyn SoftLimitObserver) {
    let most = BoundedResourceKind::UnconfirmedRuns.hard_ceiling() as usize;
    let peak = lock_queue(queue_lock).peak;
    // Runs that had started before the limit was reached can still leave orphans.
    observe_resource_soft_limit(observer, BoundedResourceKind::UnconfirmedRuns, peak.min(most));
}

/// Bounded retry pool driving unconfirmed [`Orphan`] stop handles to confirmed
/// termination with exponential backoff via injectable [`ClockPort`] and
/// [`DrainWaitPort`] seams.
pub struct OrphanPool<Clk, W = ClockDrainWait<Clk>> {
    queue: Mutex<Queue>,
    clock: Clk,
    wait: W,
}

impl<Clk: ClockPort + Clone + 'static> OrphanPool<Clk, ClockDrainWait<Clk>> {
    /// Construct an [`OrphanPool`] whose drain waits delegate to `clock` via
    /// [`ClockDrainWait`].
    #[must_use]
    pub fn with_clock(clock: Clk) -> Arc<Self> {
        let wait = ClockDrainWait::new(clock.clone());
        Self::with_clock_and_wait(clock, wait)
    }

    #[cfg(test)]
    fn new(clock: Clk) -> Arc<Self> {
        Self::with_clock(clock)
    }
}

impl<Clk: ClockPort + 'static, W: DrainWaitPort + 'static> OrphanPool<Clk, W> {
    /// Construct an [`OrphanPool`] driven by explicit [`ClockPort`] and
    /// [`DrainWaitPort`] seams.
    #[must_use]
    pub fn with_clock_and_wait(clock: Clk, wait: W) -> Arc<Self> {
        Arc::new(Self { queue: Mutex::default(), clock, wait })
    }

    /// Borrow the injected [`ClockPort`].
    #[inline]
    #[must_use]
    pub const fn clock(&self) -> &Clk {
        &self.clock
    }

    /// Borrow the injected [`DrainWaitPort`].
    #[inline]
    #[must_use]
    pub const fn wait(&self) -> &W {
        &self.wait
    }

    fn lock_queue(&self) -> MutexGuard<'_, Queue> {
        lock_queue(&self.queue)
    }

    /// Adopt `orphan` for deterministic inline draining without spawning an OS
    /// worker thread.
    pub fn adopt_inline(&self, orphan: Box<dyn Orphan>) {
        push_orphan_dyn(&self.queue, &self.clock, orphan);
    }

    /// Return the current count of unconfirmed orphans held by this pool.
    #[must_use]
    pub fn orphan_count(&self) -> usize {
        self.lock_queue().orphans()
    }

    /// Return `false` while this pool holds at least the hard-ceiling number of
    /// orphans without spawning a background worker thread.
    #[must_use]
    pub fn admits_new_run_inline(&self) -> bool {
        !are_too_many(self.orphan_count())
    }

    /// Execute one deterministic drain step: either try the longest-due orphan
    /// once, wait via [`DrainWaitPort`] with [`DrainWaitKind::OrphanCleanup`],
    /// or report [`OrphanDrainStep::Empty`].
    pub fn drain_step(&self) -> OrphanDrainStep {
        drain_step_dyn(&self.queue, &self.clock, &self.wait)
    }

    /// Drive deterministic inline draining for up to `max_steps`, returning
    /// `true` once zero orphans remain.
    pub fn drain_until_empty(&self, max_steps: usize) -> bool {
        drain_until_empty_dyn(&self.queue, &self.clock, &self.wait, max_steps)
    }

    fn adopt(self: &Arc<Self>, orphan: Box<dyn Orphan>, start_worker: StartWorker<'_>) {
        push_orphan_dyn(&self.queue, &self.clock, orphan);
        self.keep_worker(start_worker);
    }

    /// Start a worker if there are orphans and no worker.
    ///
    /// If that fails, all orphans stay. The next adoption and the next run try it again.
    fn keep_worker(self: &Arc<Self>, start_worker: StartWorker<'_>) {
        {
            let mut queue = self.lock_queue();
            if queue.worker_running || queue.waiting.is_empty() {
                return;
            }
            queue.worker_running = true;
        }
        let pool = Arc::clone(self);
        if start_worker(Box::new(move || pool.run_worker())).is_err() {
            self.lock_queue().worker_running = false;
        }
    }

    fn admits_new_run(self: &Arc<Self>, start_worker: StartWorker<'_>) -> bool {
        // Without a worker the number of orphans would never go down again.
        self.keep_worker(start_worker);
        !are_too_many(self.lock_queue().orphans())
    }

    fn run_worker(&self) {
        while drain_step_dyn(&self.queue, &self.clock, &self.wait) != OrphanDrainStep::Empty {}
    }

    #[cfg(test)]
    fn next(&self) -> Next {
        next_orphan_dyn(&self.queue, &self.clock)
    }

    #[cfg(test)]
    fn try_to_end(&self, kept: Kept) {
        try_to_end_dyn(&self.queue, &self.clock, kept);
    }

    /// Report peak orphan occupancy to `observer` against
    /// [`BoundedResourceKind::UnconfirmedRuns`].
    pub fn observe(&self, observer: &mut dyn SoftLimitObserver) {
        observe_queue_dyn(&self.queue, observer);
    }
}

static ORPHANS: LazyLock<Arc<OrphanPool<SystemClock, ClockDrainWait<SystemClock>>>> =
    LazyLock::new(|| OrphanPool::with_clock(system_clock()));

fn start_worker(task: Task) -> io::Result<()> {
    thread::Builder::new().name("symbiote-orphans".to_owned()).spawn(task).map(drop)
}

/// Give a run to the pool of this process, which tries to end it until that is confirmed.
pub fn adopt_orphan(orphan: Box<dyn Orphan>) {
    ORPHANS.adopt(orphan, &mut start_worker);
}

/// Return `false` while this process has too many orphans to start another run.
pub(crate) fn admits_new_run() -> bool {
    ORPHANS.admits_new_run(&mut start_worker)
}

/// Report to `observer` if this process ever had more orphans than one session can leave.
///
/// The number is the most that there were, and at most the hard limit.
pub fn observe_orphans(observer: &mut dyn SoftLimitObserver) {
    ORPHANS.observe(observer);
}

#[cfg(test)]
#[path = "../tests/unit/orphans.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/orphans.rs"]
mod proptests;
