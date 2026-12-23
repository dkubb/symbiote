//! What to report when a run has ended: its result, a reached time limit, or why it was stopped.
//!
//! The synchronous and the concurrent worker of both adapters use this one proved rule for each run
//! that they describe as a [`StoppedRun`]. A run that could not be started or read is reported
//! without it.

verin::verus! {
    /// How a run came to its end. Nothing of it is left running.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum StoppedRun<T, R> {
        /// It ended by itself, with this result, also if it was to be stopped for a cancel.
        Finished(T),
        /// It was stopped for a cancel, and left no result.
        Cancelled(R),
        /// It was stopped for a failure that was found before, such as a reached time limit.
        Failed(R),
    }

    /// What to report for a [`StoppedRun`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum RunVerdict<T, R> {
        /// What the result says.
        Result(T),
        /// That a time limit was reached.
        TimedOut,
        /// Why the run was stopped.
        StoppedFor(R),
    }

    impl<T, R> StoppedRun<T, R> {
        /// Decide what to report, if it is known now whether a time limit has been reached.
        ///
        /// A failure that was found before stands. Otherwise a reached time limit counts more
        /// than a result or a cancel, and a result counts more than a cancel.
        pub fn verdict(self, time_limit_reached: bool) -> (out: RunVerdict<T, R>)
            ensures
                self matches Self::Failed(reason) ==> out == RunVerdict::<T, R>::StoppedFor(reason),
                !(self is Failed) && time_limit_reached ==> out is TimedOut,
                !time_limit_reached ==> {
                    &&& self matches Self::Finished(result)
                        ==> out == RunVerdict::<T, R>::Result(result)
                    &&& self matches Self::Cancelled(reason)
                        ==> out == RunVerdict::<T, R>::StoppedFor(reason)
                },
        {
            match self {
                Self::Failed(reason) => RunVerdict::StoppedFor(reason),
                Self::Finished(result) => {
                    if time_limit_reached { RunVerdict::TimedOut } else { RunVerdict::Result(result) }
                }
                Self::Cancelled(reason) => {
                    if time_limit_reached {
                        RunVerdict::TimedOut
                    } else {
                        RunVerdict::StoppedFor(reason)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/run_verdict.rs"]
mod tests;
