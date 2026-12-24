use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::*;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct ScopedDir(PathBuf);

impl ScopedDir {
    fn new(label: &str) -> Option<Self> {
        let id = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-coord-durable-{label}-{}-{id}", std::process::id()));
        drop(std::fs::remove_dir_all(&path));
        std::fs::create_dir_all(&path).ok()?;
        Some(Self(path))
    }
}

impl Drop for ScopedDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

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
    fn session_binding(&self) -> Option<crate::SessionBinding> {
        self.inner.session_binding()
    }
    fn retention_state(&self) -> crate::WorkerRetentionState {
        self.inner.retention_state()
    }
    fn verify_session_binding(
        &self,
        expected: crate::SessionBinding,
    ) -> Result<(), crate::WorkerSessionError> {
        self.inner.verify_session_binding(expected)
    }
    fn bind_session(
        &mut self,
        binding: crate::SessionBinding,
    ) -> Result<(), crate::WorkerSessionError> {
        self.inner.bind_session(binding)
    }
    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.inner.session_initial_context()
    }
    fn verify_session_binding_with_context(
        &self,
        expected: crate::SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), crate::WorkerSessionError> {
        self.inner.verify_session_binding_with_context(expected, initial_context)
    }
    fn bind_session_with_context(
        &mut self,
        binding: crate::SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), crate::WorkerSessionError> {
        self.inner.bind_session_with_context(binding, initial_context)
    }
    fn restore_job_report_cursor(&mut self, job: JobId, cursor: crate::JobReportCursor) {
        self.inner.restore_job_report_cursor(job, cursor);
    }
    fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[crate::SteeringGuidance]) {
        self.inner.deliver_steering_guidance(job, guidance);
    }
}

fn start_durable_session(
    dir: &ScopedDir,
    session: SessionId,
    goal: &str,
) -> Option<(crate::SessionBinding, DurableMockWorker)> {
    let persistence = crate::SessionPersistence::open(&dir.0).ok()?;
    let ev_store = persistence.open_event_log().ok()?;
    let durable_ctx = persistence.open_durable_context_store::<String>().ok()?;
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    let mut coord = Coordinator::with_durable_contexts(
        ev_store,
        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
        DurableMockWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        durable_ctx,
    );
    let init = Context::try_new(vec![goal.to_owned()]).ok()?;
    drop(coord.start_session(session, wf, init, tag).ok()?);
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    let binding = coord.session_binding()?;
    let worker = coord.worker().clone();
    Some((binding, worker))
}

#[test]
fn recovers_started_session_and_returns_foreign_worker_intact_on_mismatch() {
    let checked = (|| -> Option<()> {
        let dir_a = ScopedDir::new("a")?;
        let dir_b = ScopedDir::new("b")?;
        let (binding_a, worker_a) =
            start_durable_session(&dir_a, SessionId::const_new::<91>(), "goal-A")?;
        let (binding_b, _worker_b) =
            start_durable_session(&dir_b, SessionId::const_new::<92>(), "goal-B")?;

        let drops = Arc::new(AtomicUsize::new(0));
        let foreign = DropSpyWorker { inner: worker_a, drops: Arc::clone(&drops) };
        let pers_b = crate::SessionPersistence::open(&dir_b.0).ok()?;
        let mismatch = Coordinator::try_recover_with_durable_contexts(
            pers_b.open_event_log().ok()?,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            foreign,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            pers_b.open_durable_context_store::<String>().ok()?,
        );
        let Err((returned_worker, err)) = mismatch else {
            return None;
        };
        assert_eq!(
            err,
            RuntimeError::WorkerSessionMismatch { expected: Some(binding_b), actual: binding_a }
        );
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(returned_worker.session_binding(), Some(binding_a));

        let pers_a = crate::SessionPersistence::open(&dir_a.0).ok()?;
        let mut recovered_a = Coordinator::try_recover_with_durable_contexts(
            pers_a.open_event_log().ok()?,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            returned_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            pers_a.open_durable_context_store::<String>().ok()?,
        )
        .ok()?;
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(recovered_a.session_binding(), Some(binding_a));
        let j1 = JobId::const_new::<1>();
        recovered_a.worker_mut().inner.reports.push_back(WorkerReport::Started { job: j1 });
        recovered_a.worker_mut().inner.reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });
        assert_eq!(recovered_a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered_a.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn returns_worker_intact_on_incomplete_context_recovery() {
    let checked = (|| -> Option<()> {
        let dir_a = ScopedDir::new("incomplete-a")?;
        let dir_empty = ScopedDir::new("incomplete-empty")?;
        let (_binding_a, worker_a) =
            start_durable_session(&dir_a, SessionId::const_new::<93>(), "goal-C")?;

        let drops = Arc::new(AtomicUsize::new(0));
        let spy = DropSpyWorker { inner: worker_a, drops: Arc::clone(&drops) };
        let pers_a = crate::SessionPersistence::open(&dir_a.0).ok()?;
        let pers_empty = crate::SessionPersistence::open(&dir_empty.0).ok()?;
        let res = Coordinator::try_recover_with_durable_contexts(
            pers_a.open_event_log().ok()?,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            spy,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            pers_empty.open_durable_context_store::<String>().ok()?,
        );
        let Err((_returned, err)) = res else {
            return None;
        };
        assert!(matches!(err, RuntimeError::IncompleteContextRecovery(_)));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
