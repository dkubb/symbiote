//! Probe verifying simulation worker wrappers forward steering guidance.

use std::cell::RefCell;
use std::rc::Rc;

use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, EpochMillis, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{
    CancelSignal, DispatchedJob, JobDeadlineTarget, JobReportCursor, JobReportSeq,
    ProducerProvenance, SequencedWorkerReport, SessionBinding, SteeringGuidance, WorkerError,
    WorkerJobOwnership, WorkerPort, WorkerReport, WorkerRetentionState, WorkerSessionError,
    verify_worker_session_binding, verify_worker_session_context_match,
};

#[derive(Debug, PartialEq, Eq)]
enum Given {
    Record(Vec<SteeringGuidance>),
    Dispatch(Vec<SteeringGuidance>),
}

/// Worker probe recording the exact guidance passed to provenance lookup and dispatch.
#[derive(Debug, Clone, Default)]
pub(crate) struct Probe(Rc<RefCell<Vec<Given>>>);

impl WorkerPort<String> for Probe {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.dispatch_with_guidance(job, &[])
    }

    fn dispatch_with_guidance(
        &mut self,
        _job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        self.0.borrow_mut().push(Given::Dispatch(guidance.to_vec()));
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: CancelSignal) {}

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: JobId) {}

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
        None
    }

    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
        None
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> ProducerProvenance {
        self.steered_producer_provenance(job, &[])
    }

    fn steered_producer_provenance(
        &self,
        _job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> ProducerProvenance {
        self.0.borrow_mut().push(Given::Record(guidance.to_vec()));
        ProducerProvenance::Synthetic
    }

    fn current_epoch_millis(&self) -> Option<EpochMillis> {
        None
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }

    fn retention_state(&self) -> WorkerRetentionState {
        WorkerRetentionState::Clean
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        verify_worker_session_binding(self.session_binding(), self.retention_state(), expected)
    }

    fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
        Ok(())
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        None
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        verify_worker_session_context_match(
            self.verify_session_binding(expected),
            self.session_binding(),
            self.session_initial_context().is_none_or(|ctx| ctx == initial_context),
            expected,
        )
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_with_context(binding, initial_context)?;
        self.bind_session(binding)
    }

    fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
}

pub(crate) fn job() -> DispatchedJob<String> {
    DispatchedJob {
        job_id: JobId::const_new::<1>(),
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
        deadline_epoch_ms: None,
    }
}

pub(crate) fn hint(text: &str) -> Option<SteeringGuidance> {
    SteeringGuidance::try_new(text.to_owned()).ok()
}

/// Assert that `wrap` forwards guidance through both provenance lookup and steered dispatch.
pub(crate) fn assert_passes_guidance_on<W: WorkerPort<String>>(wrap: impl FnOnce(Probe) -> W) {
    let checked = hint("first").zip(hint("second")).map(|(first, second)| {
        let probe = Probe::default();
        let mut port = wrap(probe.clone());
        let guidance = vec![first, second];

        let _provenance = port.steered_producer_provenance(&job(), &guidance);
        assert!(port.dispatch_with_guidance(job(), &guidance).is_ok());
        let _plain_provenance = port.producer_provenance(&job());
        assert!(port.dispatch(job()).is_ok());

        assert_eq!(
            *probe.0.borrow(),
            [
                Given::Record(guidance.clone()),
                Given::Dispatch(guidance),
                Given::Record(Vec::new()),
                Given::Dispatch(Vec::new()),
            ]
        );
    });
    assert_eq!(checked, Some(()));
}
