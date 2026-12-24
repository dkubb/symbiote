use super::*;
use crate::{JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};

type Coord = Coordinator<
    String,
    FailingStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    DurableMockWorker,
    DeterministicEnv,
>;

const JOB: JobId = JobId::const_new::<1>();

/// Start a session whose only `Job` runs on `worker`.
fn running_on(worker: DurableMockWorker) -> Option<Coord> {
    let mut coord = Coordinator::new(
        FailingStore::new(false, false, false),
        InMemoryPatternCatalog::new(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    let workflow = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    drop(coord.start_session(SessionId::const_new::<1>(), workflow, Context::empty(), tag).ok()?);
    assert!(coord.tick().is_ok());
    assert!(coord.tick().is_ok());
    coord.worker.reports.push_back(WorkerReport::Started { job: JOB });
    assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::Running));
    Some(coord)
}

fn recover(before: &Coord, worker: DurableMockWorker) -> Option<Coord> {
    let mut store = FailingStore::new(false, false, false);
    store.inner = before.store().inner.clone();
    Coordinator::recover(
        store,
        InMemoryPatternCatalog::new(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        before.contexts().clone(),
    )
    .ok()
}

fn phase_after_tick(coord: &mut Coord) -> Option<JobPhase> {
    assert!(coord.tick().is_ok());
    coord.view().job(JOB).map(symbiote_kernel::JobRecord::phase)
}

/// Let the worker doubt its `Job`, and then neither run nor claim it.
///
/// The fields are used directly: a worker makes progress without `worker_mut`.
fn doubt_and_let_go(coord: &mut Coord) {
    coord.worker.reports.push_back(WorkerReport::InDoubt { job: JOB });
    assert_eq!(phase_after_tick(coord), Some(JobPhase::InDoubt));
    coord.worker.in_flight.clear();
    assert_eq!(phase_after_tick(coord), Some(JobPhase::InDoubt));
}

/// A worker of the same session that holds nothing.
fn bound_empty_worker(coord: &Coord) -> Option<DurableMockWorker> {
    let mut worker = DurableMockWorker::default();
    worker.bind_session(coord.session_binding()?).ok()?;
    Some(worker)
}

#[test]
fn found_when_a_report_held_at_recovery_resumes_the_job() {
    let checked = (|| -> Option<()> {
        let mut before = running_on(DurableMockWorker::default())?;
        doubt_and_let_go(&mut before);
        let mut holder = before.worker().clone();
        holder.unacked = Some(WorkerReport::Reconciled { job: JOB });

        let mut after = recover(&before, holder)?;

        assert_eq!(phase_after_tick(&mut after), Some(JobPhase::Running));
        assert_eq!(phase_after_tick(&mut after), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn found_when_a_queued_report_of_the_old_worker_resumes_the_job() {
    let checked = (|| -> Option<()> {
        let mut coord = running_on(DurableMockWorker::default())?;
        doubt_and_let_go(&mut coord);
        coord.worker.reports.push_back(WorkerReport::Reconciled { job: JOB });
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        coord.store_mut().fail_accept = false;

        *coord.worker_mut() = bound_empty_worker(&coord)?;

        assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::Running));
        assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn found_when_a_fresh_worker_follows_one_that_never_claims_its_jobs() {
    let checked = (|| -> Option<()> {
        let silent = DurableMockWorker { claims_nothing: true, ..Default::default() };
        let mut coord = running_on(silent)?;
        // Such a worker says nothing about its jobs, so a sync with it must not doubt them.
        let _ = coord.worker_mut();
        assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::Running));

        *coord.worker_mut() = DurableMockWorker::default();

        assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn found_when_a_worker_lets_go_of_a_job_that_it_owned_when_it_was_new() {
    let checked = (|| -> Option<()> {
        let silent = DurableMockWorker { claims_nothing: true, ..Default::default() };
        let mut coord = running_on(silent)?;
        // A refused command binds a fresh worker, but doesn't ask it about its jobs yet.
        *coord.worker_mut() = DurableMockWorker::default();
        assert!(coord.request_cancel(JobId::const_new::<99>()).is_err());
        let mut holder = coord.worker.clone();
        assert!(holder.session_binding().is_some());
        let _ = holder.in_flight.insert(JOB);
        *coord.worker_mut() = holder;
        assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::Running));

        doubt_and_let_go(&mut coord);
        // Otherwise the report itself counts as a claim, and is noted as one.
        coord.worker.claims_nothing = true;
        coord.worker.reports.push_back(WorkerReport::Reconciled { job: JOB });
        assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::Running));
        assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::Running));

        let _ = coord.worker_mut();

        assert_eq!(phase_after_tick(&mut coord), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn found_when_a_worker_lets_go_of_a_job_that_it_owned_at_recovery() {
    let checked = (|| -> Option<()> {
        let before = running_on(DurableMockWorker::default())?;
        let mut after = recover(&before, before.worker().clone())?;
        doubt_and_let_go(&mut after);
        // Otherwise the report itself counts as a claim, and is noted as one.
        after.worker.claims_nothing = true;
        after.worker.reports.push_back(WorkerReport::Reconciled { job: JOB });
        assert_eq!(phase_after_tick(&mut after), Some(JobPhase::Running));
        // A report of the present worker is believed until the worker may have changed.
        assert_eq!(phase_after_tick(&mut after), Some(JobPhase::Running));

        let _ = after.worker_mut();

        assert_eq!(phase_after_tick(&mut after), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn a_held_reconciled_report_for_a_job_that_was_never_in_doubt_is_refused() {
    let checked = (|| -> Option<()> {
        let job = JobId::const_new::<1>();
        let running = make_running_durable_session(SessionId::const_new::<87>(), "goal")?;
        let mut holder = running.worker().clone();
        holder.unacked = Some(WorkerReport::Reconciled { job });
        let mut recovered = Coordinator::recover(
            running.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            holder,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            running.contexts().clone(),
        )
        .ok()?;

        // The `Job` runs, but not because of this report, so the log must say so.
        let refused = recovered.view().event_log().rejected().len();
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(recovered.view().event_log().rejected().len(), refused + 1);
        assert_eq!(
            recovered.view().job(job).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn stateless_worker_wrapped_in_ordered_port_is_not_falsely_doubted_after_worker_mut() {
    let checked = (|| -> Option<()> {
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            OrderedWorkerPort::new(MockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let workflow = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        drop(
            coord
                .start_session(SessionId::const_new::<1>(), workflow, Context::empty(), tag)
                .ok()?,
        );
        assert!(coord.tick().is_ok());
        assert!(coord.tick().is_ok());
        assert!(
            coord
                .worker_mut()
                .enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::Started { job: JOB },
                })
                .is_ok()
        );
        assert!(coord.tick().is_ok());
        assert_eq!(
            coord.view().job(JOB).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );

        // Inspecting the same stateless worker via worker_mut() must not falsely mark
        // the running job InDoubt just because OrderedWorkerPort held the Started report
        // before acknowledgement.
        let _ = coord.worker_mut();
        assert!(coord.tick().is_ok());
        assert_eq!(
            coord.view().job(JOB).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Running)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
