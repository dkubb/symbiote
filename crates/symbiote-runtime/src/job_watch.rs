//! Which `Job`s must be checked for a worker that runs them.
//!
//! A worker can say that it owns a `Job`, but not that it lacks one: "unknown" is also the
//! answer of a worker that tracks nothing. So a missing claim counts only if there is a reason
//! to expect one. The rules for that are here, and proved for each `Job`.

use std::collections::{BTreeMap, BTreeSet};

use symbiote_kernel::{JobId, JobPhase};

verin::verus! {
    /// Where a worker's report was before the coordinator took it in.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum ReportOrigin {
        /// The present worker handed it over in a poll.
        Polled,
        /// The worker still held it at recovery, or after it may have been exchanged.
        Held,
        /// It waited in the queue when the worker may have been exchanged.
        Displaced,
    }

    impl ReportOrigin {
        /// Return `true` when another worker may hold the `Job`, and must be told that it ended.
        pub(crate) const fn may_be_of_another_worker(self) -> (out: bool)
            ensures
                out <==> self is Displaced,
        {
            matches!(self, Self::Displaced)
        }
    }

    /// Whether the present worker was brought up to date since it may have been exchanged.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorkerSync {
        /// It is up to date.
        Done,
        /// It must be synced.
        Due,
        /// It must be synced, and it is a new worker that took over from a bound one.
        DueForNewWorker,
    }

    impl WorkerSync {
        /// Return `true` when the worker must be synced.
        pub(crate) const fn is_due(self) -> (out: bool)
            ensures
                out <==> !(self is Done),
        {
            !matches!(self, Self::Done)
        }

        /// Return `true` when a new worker took over from a bound one.
        pub(crate) const fn is_for_new_worker(self) -> (out: bool)
            ensures
                out <==> self is DueForNewWorker,
        {
            matches!(self, Self::DueForNewWorker)
        }

        /// Note that the worker may have been exchanged. A new worker stays known as new.
        pub(crate) const fn worker_borrowed(self) -> (out: Self)
            ensures
                out.is_due_spec(),
                out is DueForNewWorker <==> self is DueForNewWorker,
        {
            match self {
                Self::Done | Self::Due => Self::Due,
                Self::DueForNewWorker => Self::DueForNewWorker,
            }
        }

        /// Take in that the worker is bound to the session now. If it was unbound until now, and
        /// a bound worker came before it, it is a new one.
        pub(crate) const fn worker_bound(
            self,
            had_bound_worker: bool,
            was_unbound: bool,
        ) -> (out: Self)
            ensures
                out is Done <==> self is Done,
                out is DueForNewWorker <==> self is DueForNewWorker
                    || (self is Due && had_bound_worker && was_unbound),
        {
            match self {
                Self::Due if had_bound_worker && was_unbound => Self::DueForNewWorker,
                Self::Done | Self::Due | Self::DueForNewWorker => self,
            }
        }

        /// Specification of [`Self::is_due`].
        pub(crate) open spec fn is_due_spec(self) -> bool {
            !(self is Done)
        }
    }

    /// What must happen to a `Job` that no worker runs.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum LostJob {
        /// It goes into doubt.
        Doubt,
        /// It observed its cancellation, so it ends as cancelled.
        Cancel,
    }

    /// Specification test that a worker is expected to run a `Job` in this phase.
    pub(crate) open spec fn spec_needs_worker(phase: JobPhase) -> bool {
        phase is Submitted || phase is Running || phase is CancelObserved
    }

    /// Return what must happen if no worker runs a `Job` in this phase.
    pub(crate) const fn if_lost(phase: JobPhase) -> (out: Option<LostJob>)
        ensures
            out is Some <==> spec_needs_worker(phase),
            out == Some(LostJob::Cancel) <==> phase is CancelObserved,
    {
        match phase {
            JobPhase::Submitted | JobPhase::Running => Some(LostJob::Doubt),
            JobPhase::CancelObserved => Some(LostJob::Cancel),
            JobPhase::Created
            | JobPhase::InDoubt
            | JobPhase::Succeeded
            | JobPhase::Failed
            | JobPhase::Cancelled
            | JobPhase::Retried => None,
        }
    }

    /// What is known about the worker of one `Job`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct JobWatch {
        checked: bool,
        claimed: bool,
    }

    impl JobWatch {
        /// Specification test that the `Job` is lost as soon as no worker claims it.
        pub(crate) closed spec fn spec_checked(self) -> bool {
            self.checked
        }

        /// Specification test that a worker claimed the `Job`, so that it can be seen to lose it.
        pub(crate) closed spec fn spec_claimed(self) -> bool {
            self.claimed
        }

        /// Know nothing.
        pub(crate) const fn nothing() -> (out: Self)
            ensures
                !out.spec_checked(),
                !out.spec_claimed(),
        {
            Self { checked: false, claimed: false }
        }

        /// Return `true` when nothing is known.
        const fn is_nothing(self) -> (out: bool)
            ensures
                out <==> !self.spec_checked() && !self.spec_claimed(),
        {
            !self.checked && !self.claimed
        }

        /// Take in what the worker says after it may have been exchanged, or at recovery.
        ///
        /// A `Job` that needs a worker is checked from now on if the worker is new, if its
        /// cancellation was observed, or if it was claimed before and is not claimed now.
        const fn after_worker_change(
            self,
            phase: JobPhase,
            new_worker: bool,
            owned: bool,
        ) -> (out: Self)
            ensures
                out.spec_checked() <==> self.spec_checked() || (spec_needs_worker(phase) && (
                    new_worker || phase is CancelObserved || (self.spec_claimed() && !owned)
                )),
                out.spec_claimed() <==> spec_needs_worker(phase) && owned
                    && (self.spec_claimed() || new_worker),
        {
            let needs_worker = if_lost(phase).is_some();
            let lost = self.claimed && !owned;
            let cancelling = matches!(phase, JobPhase::CancelObserved);
            Self {
                checked: self.checked || (needs_worker && (new_worker || cancelling || lost)),
                claimed: needs_worker && owned && (self.claimed || new_worker),
            }
        }

        /// Take in an event by which a worker runs the `Job`.
        ///
        /// Only a worker that just said so is believed. After any other report the `Job` is
        /// checked, because the worker that sent it may be gone.
        const fn after_run_report(self, origin: ReportOrigin, owned: bool) -> (out: Self)
            ensures
                out.spec_checked() <==> self.spec_checked() || !(origin is Polled),
                out.spec_claimed() <==> self.spec_claimed() || owned,
        {
            Self {
                checked: self.checked || !matches!(origin, ReportOrigin::Polled),
                claimed: self.claimed || owned,
            }
        }

        /// Stop the check, because the `Job` needs no worker, or the loss was recorded.
        const fn unchecked(self) -> (out: Self)
            ensures
                !out.spec_checked(),
                out.spec_claimed() == self.spec_claimed(),
        {
            Self { checked: false, claimed: self.claimed }
        }

        /// Return what must happen to the `Job` now, if it is checked and no worker claims it.
        const fn lost(self, phase: JobPhase, owned: bool) -> (out: Option<LostJob>)
            ensures
                out is Some <==> self.spec_checked() && spec_needs_worker(phase) && !owned,
                out == Some(LostJob::Cancel) ==> phase is CancelObserved,
                out == Some(LostJob::Doubt) ==> !(phase is CancelObserved),
        {
            if self.checked && !owned { if_lost(phase) } else { None }
        }
    }
}

/// The [`JobWatch`] of every `Job` about which something is known.
#[derive(Debug)]
pub(crate) struct JobWatches(BTreeMap<JobId, JobWatch>);

impl JobWatches {
    pub(crate) const fn new() -> Self {
        Self(BTreeMap::new())
    }

    fn update(&mut self, job: JobId, change: impl FnOnce(JobWatch) -> JobWatch) {
        let watch = change(self.0.get(&job).copied().unwrap_or(JobWatch::nothing()));
        if watch.is_nothing() {
            let _ = self.0.remove(&job);
        } else {
            let _ = self.0.insert(job, watch);
        }
    }

    /// Apply [`JobWatch::after_worker_change`] to `jobs` and to every `Job` known here.
    pub(crate) fn worker_changed(
        &mut self,
        jobs: BTreeSet<JobId>,
        new_worker: bool,
        phase: &dyn Fn(JobId) -> Option<JobPhase>,
        owned: &dyn Fn(JobId) -> bool,
    ) {
        let mut all = jobs;
        all.extend(self.0.keys().copied());
        for job in all {
            let phase = phase(job);
            let owned = phase.and_then(if_lost).is_some() && owned(job);
            // Nothing is kept about a `Job` that nobody knows.
            self.update(job, |watch| {
                phase.map_or(JobWatch::nothing(), |phase| {
                    watch.after_worker_change(phase, new_worker, owned)
                })
            });
        }
    }

    /// Apply [`JobWatch::after_run_report`].
    pub(crate) fn runs(&mut self, job: JobId, origin: ReportOrigin, owned: bool) {
        self.update(job, |watch| watch.after_run_report(origin, owned));
    }

    /// Note whether the worker claims the `Job` that it just took. The present worker is believed,
    /// as after a report that it hands over in a poll.
    pub(crate) fn dispatched(&mut self, job: JobId, owned: bool) {
        self.runs(job, ReportOrigin::Polled, owned);
    }

    /// Forget a `Job` that ended.
    pub(crate) fn ended(&mut self, job: JobId) {
        let _ = self.0.remove(&job);
    }

    /// Note that the loss of `job` was recorded.
    pub(crate) fn loss_recorded(&mut self, job: JobId) {
        self.update(job, JobWatch::unchecked);
    }

    /// Find the first lost `Job`. Stops the checks of jobs that need no worker.
    pub(crate) fn next_lost(
        &mut self,
        phase: &dyn Fn(JobId) -> Option<JobPhase>,
        owned: &dyn Fn(JobId) -> bool,
    ) -> Option<(JobId, LostJob)> {
        self.0.retain(|&job, watch| {
            if phase(job).and_then(if_lost).is_none() {
                *watch = watch.unchecked();
            }
            !watch.is_nothing()
        });
        self.0.iter().filter(|(_, watch)| watch.checked).find_map(|(&job, watch)| {
            let lost = phase(job).and_then(|phase| watch.lost(phase, owned(job)));
            lost.map(|lost| (job, lost))
        })
    }
}

#[cfg(test)]
#[path = "../tests/unit/job_watch.rs"]
mod tests;
