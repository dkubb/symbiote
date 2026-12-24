use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

struct DropSpyWorker {
    inner: DurableMockWorker,
    drops: Arc<AtomicUsize>,
}

impl Drop for DropSpyWorker {
    fn drop(&mut self) {
        let _ = self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl WorkerPort<String> for DropSpyWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.inner.dispatch(job)
    }

    fn send_cancel(&mut self, job: JobId, signal: crate::CancelSignal) {
        self.inner.send_cancel(job, signal);
    }

    fn producer_provenance(&self, job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        self.inner.producer_provenance(job)
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.inner.poll_report()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.inner.poll_durable_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<String>> {
        self.inner.poll_sequenced_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.inner.acknowledge_report(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.inner.unacknowledged_report()
    }

    fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
        self.inner.unacknowledged_report_seq()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        self.inner.job_ownership(job)
    }

    fn next_job_deadline(
        &self,
        target: crate::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        self.inner.next_job_deadline(target)
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        self.inner.current_epoch_millis()
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.inner.session_binding()
    }

    fn retention_state(&self) -> crate::domain::WorkerRetentionState {
        self.inner.retention_state()
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        self.inner.verify_session_binding(expected)
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.inner.bind_session(binding)
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.inner.session_initial_context()
    }

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.inner.verify_session_binding_with_context(expected, initial_context)
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.inner.bind_session_with_context(binding, initial_context)
    }

    fn restore_job_report_cursor(&mut self, job: JobId, cursor: crate::JobReportCursor) {
        self.inner.restore_job_report_cursor(job, cursor);
    }

    fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[crate::SteeringGuidance]) {
        self.inner.deliver_steering_guidance(job, guidance);
    }
}

#[test]
fn preserves_coordinator_and_worker_without_dropping_after_start() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let drops = Arc::new(AtomicUsize::new(0));
        let spy = DropSpyWorker { inner: DurableMockWorker::default(), drops: Arc::clone(&drops) };
        let salt_1 = crate::domain::SessionRunSalt::const_new::<1>();
        let salt_2 = crate::domain::SessionRunSalt::const_new::<2>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            spy,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        )
        .try_with_run_salt(salt_1)
        .ok()?;
        assert_eq!(coord.run_salt(), Some(salt_1));
        drop(
            coord
                .start_session(
                    SessionId::const_new::<84>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        let Err((mut returned, err)) = coord.try_with_run_salt(salt_2) else {
            return None;
        };
        assert_eq!(err, RuntimeError::Kernel(KernelError::SessionAlreadyStarted));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(returned.run_salt(), Some(salt_1));
        // Coordinator remains usable after rejection.
        assert!(matches!(returned.tick().ok()?, TickOutcome::Progressed(_)));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(returned);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
