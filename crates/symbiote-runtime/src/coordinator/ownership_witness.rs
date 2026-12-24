//! Move-once worker ownership witnesses enforced before in-doubt or cancellation transitions.

use symbiote_kernel::{ExecutionView, JobId, JobLifecycle, KernelError};

use crate::coordinator::RuntimeError;
use crate::domain::WorkerJobOwnership;

/// Move-once witness proving a `WorkerPort` does not report
/// [`WorkerJobOwnership::Owned`] for `job` when validated.
#[derive(Debug)]
pub(super) struct UnownedJobWitness {
    job: JobId,
}

/// Move-once witness proving `job` is unowned and currently in
/// [`JobLifecycle::InDoubt`] with an active cancellation signal.
#[derive(Debug)]
pub(super) struct UnownedCancelledInDoubtWitness {
    job: JobId,
}

impl UnownedJobWitness {
    pub(super) const fn probe(
        job: JobId,
        ownership: WorkerJobOwnership,
    ) -> Result<Self, RuntimeError> {
        if ownership.is_owned() {
            Err(RuntimeError::WorkerStillOwnsJob(job))
        } else {
            Ok(Self { job })
        }
    }

    pub(super) fn into_cancelled_in_doubt(
        self,
        view: ExecutionView<'_>,
    ) -> Result<UnownedCancelledInDoubtWitness, RuntimeError> {
        let job = self.job;
        let Some(record) = view.job(job) else {
            return Err(RuntimeError::Kernel(KernelError::UnknownJob(job)));
        };
        match record.lifecycle {
            JobLifecycle::InDoubt { cancel_request: Some(_), .. } => {
                Ok(UnownedCancelledInDoubtWitness { job })
            }
            JobLifecycle::InDoubt { cancel_request: None, .. } => {
                Err(RuntimeError::Kernel(KernelError::CancelNotRequested(job)))
            }
            _ => Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                job,
                phase: record.phase(),
            })),
        }
    }

    pub(super) const fn into_job(self) -> JobId {
        self.job
    }
}

impl UnownedCancelledInDoubtWitness {
    pub(super) const fn into_job(self) -> JobId {
        self.job
    }
}
