//! What the end of a runner call proves about the process that it may have started.

use crate::orphans::LastStop;

use super::{BoxedSpawnedProcess, ProcessError, ProcessFailure, ProcessOutput};

verin::verus! {
    /// Proof that a runner call left nothing running: it returned and said so, or it was skipped.
    ///
    /// The field is private, so only this module can make one, and only from what is
    /// known of the call. That the thread of the call is gone proves nothing: it may have panicked.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct RunStopped(());
}

impl RunStopped {
    /// Make the proof that a test needs for a witness.
    #[cfg(test)]
    pub(crate) const fn for_test() -> Self {
        Self(())
    }
}

/// A run that may have left its process behind.
#[derive(Debug)]
pub(crate) struct UnconfirmedRun {
    pub(crate) error: ProcessError,
    pub(crate) stop_handle: LastStop<BoxedSpawnedProcess>,
}

impl ProcessError {
    /// Return `true` when the error itself says that nothing is left running.
    ///
    /// There is no wildcard here, so that each new error must be judged.
    pub(super) const fn confirms_stop(&self) -> bool {
        match self {
            Self::SpawnFailed { .. }
            | Self::TooManyOrphans
            | Self::IoFailed(_)
            | Self::TimedOut { .. }
            | Self::IncompleteOutput(_)
            | Self::NoScriptedResponse => true,
            Self::UnconfirmedTermination(_) | Self::RunnerPanicked => false,
        }
    }
}

impl ProcessFailure {
    /// Decide whether this failure proves that nothing is left running.
    ///
    /// All code that frees the capacity of a failed run must ask here. A
    /// [`ProcessFailure::Terminal`] is not enough: anyone can build one around an error that
    /// says the opposite.
    pub(crate) fn confirm_stop(self) -> Result<(ProcessError, RunStopped), UnconfirmedRun> {
        match self {
            Self::Terminal(error) if error.confirms_stop() => Ok((error, RunStopped(()))),
            Self::Terminal(error) => {
                Err(UnconfirmedRun { error, stop_handle: LastStop::new(None) })
            }
            Self::Unconfirmed { error, stop_handle } => {
                Err(UnconfirmedRun { error, stop_handle: LastStop::new(stop_handle) })
            }
        }
    }
}

/// How a runner call on a background thread ended.
///
/// The proof is what the call returned. A panic after that, such as in the `Drop` of the
/// runner, doesn't take it back: the call had already said that nothing is left of the process.
pub(super) enum RunEnd {
    /// Nothing is left running. There is no result if the call was skipped or cancelled.
    Stopped(RunStopped, Option<Result<ProcessOutput, ProcessError>>),
    /// The process may still run.
    Unconfirmed(UnconfirmedRun),
}

impl RunEnd {
    /// Take in what a runner call returned. `Ok(None)` also stands for a call that was skipped.
    pub(super) fn of_call(returned: Result<Option<ProcessOutput>, ProcessFailure>) -> Self {
        match returned.map_err(ProcessFailure::confirm_stop) {
            Ok(output) => Self::Stopped(RunStopped(()), output.map(Ok)),
            Err(Ok((error, stopped))) => Self::Stopped(stopped, Some(Err(error))),
            Err(Err(run)) => Self::Unconfirmed(run),
        }
    }

    /// Return the end of a call that never returned.
    pub(super) const fn panicked() -> Self {
        Self::Unconfirmed(UnconfirmedRun {
            error: ProcessError::RunnerPanicked,
            stop_handle: LastStop::new(None),
        })
    }

    /// Drop the result of a call whose cancel came before its thread had looked at the result, but
    /// keep what is known about its process. A cancel that comes later must not use this.
    pub(super) fn without_result(self) -> Self {
        match self {
            Self::Stopped(stopped, _) => Self::Stopped(stopped, None),
            Self::Unconfirmed(run) => Self::Unconfirmed(run),
        }
    }
}
