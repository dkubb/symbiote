use symbiote_event_log::{Accepted, DiagnosticTimestamp};
use symbiote_kernel::ExecutionView;

use super::*;
use crate::domain::{JobReportCursor, JobReportSeq, StoreCapacityResource};
use crate::event_store::{AcceptedReportMetadata, EventLogSnapshot, EventLogStore, StoreError};
use crate::{
    BoundedResourceKind, MAX_STORED_REFUSALS_PER_JOB, OrderedWorkerPort,
    RecordingSoftLimitObserver, RefusalLimit, ReportDropCause, ReportRefusalReason,
    SequencedWorkerReport,
};

#[derive(Debug, Clone)]
struct RefusalsFullStore {
    inner: InMemoryEventLogStore,
    reject_when_full: bool,
    fail_next_cursor: bool,
}

impl EventLogStore for RefusalsFullStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
        self.inner.persist_accepted(event)
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &Accepted<Fact>,
        metadata: &AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if self.reject_when_full {
            return Err(StoreError::CapacityExceeded {
                resource: StoreCapacityResource::RejectedReasonBytes,
                limit: 1,
            });
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: JobReportCursor,
    ) -> Result<(), StoreError> {
        if self.fail_next_cursor {
            self.fail_next_cursor = false;
            return Err(StoreError::LockHeld);
        }
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn accepted_report_metadata(&self, id: EventId) -> Option<AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(id)
    }

    fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[derive(Debug, Default)]
struct RepeatOnceEnv {
    inner: DeterministicEnv,
    override_next_worker_id: Option<EventId>,
}

impl crate::RuntimeEnv for RepeatOnceEnv {
    fn next_event_id(
        &mut self,
        producer: symbiote_event_log::ProducerId,
    ) -> Result<EventId, crate::EnvError> {
        if producer == crate::WORKER_PRODUCER
            && let Some(id) = self.override_next_worker_id.take()
        {
            return Ok(id);
        }
        self.inner.next_event_id(producer)
    }

    fn next_job_id(&mut self) -> Result<JobId, crate::EnvError> {
        self.inner.next_job_id()
    }

    fn next_scope_id(&mut self) -> Result<symbiote_kernel::ScopeInstanceId, crate::EnvError> {
        self.inner.next_scope_id()
    }

    fn next_revision_id(&mut self) -> Result<symbiote_kernel::RevisionId, crate::EnvError> {
        self.inner.next_revision_id()
    }

    fn diagnostic_timestamp(&self) -> DiagnosticTimestamp {
        self.inner.diagnostic_timestamp()
    }

    fn advance_past_state(&mut self, view: &ExecutionView<'_>) {
        self.inner.advance_past_state(view);
    }
}

#[test]
fn refusal_persist_error_origin_covers_all_branches() {
    use super::super::super::persisted::{PersistErrorOrigin, refusal_persist_error_origin};

    let full_err =
        StoreError::CapacityExceeded { resource: StoreCapacityResource::RejectedEvents, limit: 16 };
    let other_err = StoreError::LockHeld;
    let domain_ref = symbiote_event_log::Refusal::DomainRejected(KernelError::SessionNotStarted);
    let cap_ref: symbiote_event_log::Refusal<KernelError> =
        symbiote_event_log::Refusal::CapacityExceeded;

    assert_eq!(refusal_persist_error_origin(&other_err, &domain_ref), PersistErrorOrigin::Other);
    assert_eq!(refusal_persist_error_origin(&full_err, &cap_ref), PersistErrorOrigin::Other);
    assert_eq!(
        refusal_persist_error_origin(&full_err, &domain_ref),
        PersistErrorOrigin::RefusalWithoutRoom(ReportRefusalReason::DomainRejected(
            KernelError::SessionNotStarted
        ))
    );
}

#[test]
fn per_job_refusal_cap_drops_excess_recycles_id_and_records_valid_success() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<801>(), wf, Context::empty(), tag).ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);

        let j1 = JobId::const_new::<1>();
        let mut seq = 1u64;
        let mut push =
            |c: &mut Coordinator<_, _, _, OrderedWorkerPort<DurableMockWorker, String>, _, _>,
             report: WorkerReport<String>| {
                let s = JobReportSeq::try_from_u64(seq)?;
                seq += 1;
                c.worker_mut()
                    .enqueue_sequenced_report(SequencedWorkerReport { seq: s, report })
                    .ok()
            };
        for _ in 0..MAX_STORED_REFUSALS_PER_JOB {
            push(&mut coord, WorkerReport::Reconciled { job: j1 })?;
            assert_eq!(coord.tick().ok()?.kind(), TickKind::ReportRefused);
        }
        assert_eq!(coord.max_stored_refusals_of_job(), MAX_STORED_REFUSALS_PER_JOB as usize);
        let mut obs = RecordingSoftLimitObserver::new();
        coord.observe_soft_limits(&mut obs);
        assert!(obs.get(BoundedResourceKind::StoredRefusalsOfJob).is_some());

        // 33rd refused report is dropped with RefusalLimit::Job, persists its cursor, and recycles its EventId.
        push(&mut coord, WorkerReport::Reconciled { job: j1 })?;
        let expected_recycled = EventId::try_new(
            crate::WORKER_PRODUCER.as_u16(),
            u64::from(MAX_STORED_REFUSALS_PER_JOB) + 1,
        )
        .ok()?;
        assert!(matches!(
            coord.tick().ok()?,
            TickOutcome::ReportDropped {
                job,
                cause: ReportDropCause::RefusalNotStored { limit: RefusalLimit::Job, .. },
            } if job == j1
        ));
        assert_eq!(
            coord.store().job_report_cursor(j1),
            Some(JobReportCursor::Next(JobReportSeq::const_new::<34>()))
        );

        // Valid Started + Succeeded behind the dropped refusals reuse the recycled EventId and complete.
        push(&mut coord, WorkerReport::Started { job: j1 })?;
        let started = coord.tick().ok()?;
        assert!(matches!(started, TickOutcome::Progressed(acc) if acc.id() == expected_recycled));
        push(
            &mut coord,
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: None,
            },
        )?;
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Completed);

        // Recovery starts per-job refusal counts at zero.
        let recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.max_stored_refusals_of_job(), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn full_log_rejected_cap_drops_refusals_and_admits_valid_success() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator {
            persisted: super::super::super::persisted::PersistedState::with_max_events(
                InMemoryEventLogStore::new(),
                symbiote_event_log::EventCapacity::const_new::<16>(),
            ),
            catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            worker: MockWorker::default(),
            env: DeterministicEnv::new(),
            policy: SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            contexts: ContextStore::<String>::new(),
            context_sink: crate::NoopContextSink,
            artifacts: crate::InMemoryArtifactStore::new(),
            pending_reports: VecDeque::new(),
            pending_dispatch_failure: None,
            job_watches: crate::job_watch::JobWatches::new(),
            cancel_terminal_deadlines: BTreeMap::new(),
            session_binding: None,
            session_initial_context_id: None,
            run_salt: None,
            worker_sync: crate::job_watch::WorkerSync::Done,
            worker_was_bound: false,
            persisted_report_metadata: BTreeMap::new(),
            persisted_reports: BTreeMap::new(),
            stored_refusals: BTreeMap::new(),
            spare_report_event_id: None,
        };
        drop(coord.start_session(SessionId::const_new::<802>(), wf, Context::empty(), tag).ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);

        let j1 = JobId::const_new::<1>();
        for _ in 0..16 {
            coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
            assert_eq!(coord.tick().ok()?.kind(), TickKind::ReportRefused);
        }
        for _ in 0..3 {
            coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
            assert!(matches!(
                coord.tick().ok()?,
                TickOutcome::ReportDropped {
                    job,
                    cause: ReportDropCause::RefusalNotStored { limit: RefusalLimit::Log, .. },
                } if job == j1
            ));
        }
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Completed);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn store_refusals_full_drops_refusal_watches_swapped_orphan_and_admits_valid_report() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let store = RefusalsFullStore {
            inner: InMemoryEventLogStore::new(),
            reject_when_full: false,
            fail_next_cursor: false,
        };
        let mut coord = Coordinator::new(
            store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            OrderedWorkerPort::new(MockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<803>(), wf, Context::empty(), tag).ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        let j1 = JobId::const_new::<1>();
        coord
            .worker_mut()
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            })
            .ok()?;
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);

        // Simulate a store whose refusal byte/count budget is exhausted, and swap in a fresh
        // worker holding a refused report (BUG-067 + BUG-080 combined).
        coord.store_mut().reject_when_full = true;
        let binding = coord.session_binding()?;
        let mut swapped = OrderedWorkerPort::new(MockWorker::default());
        swapped.bind_session_with_context(binding, &Context::empty()).ok()?;
        swapped.restore_job_seq(j1, JobReportSeq::const_new::<2>());
        swapped
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::Reconciled { job: j1 },
            })
            .ok()?;
        assert_eq!(swapped.poll_durable_report(), Some(WorkerReport::Reconciled { job: j1 }));
        *coord.worker_mut() = swapped;

        // First attempt fails cursor persistence inside drop_refused; retry succeeds.
        coord.store_mut().fail_next_cursor = true;
        assert_eq!(coord.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
        assert!(matches!(
            coord.tick().ok()?,
            TickOutcome::ReportDropped {
                job,
                cause: ReportDropCause::RefusalNotStored { limit: RefusalLimit::Log, .. },
            } if job == j1
        ));
        // Cursor for seq=2 was persisted and orphan watch detects the unowned Running job on next tick.
        assert_eq!(
            coord.store().job_report_cursor(j1),
            Some(JobReportCursor::Next(JobReportSeq::const_new::<3>()))
        );
        let next = coord.tick().ok()?;
        assert!(matches!(
            next,
            TickOutcome::Progressed(acc) if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn repeated_event_id_refusal_does_not_consume_per_job_refusal_budget() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            RepeatOnceEnv::default(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<804>(), wf, Context::empty(), tag).ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);

        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        let first = coord.tick().ok()?;
        let TickOutcome::ReportRefused { id: first_id, .. } = first else {
            return None;
        };
        assert_eq!(coord.max_stored_refusals_of_job(), 1);

        coord.env.override_next_worker_id = Some(first_id);
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        let repeat = coord.tick().ok()?;
        assert!(matches!(
            repeat,
            TickOutcome::ReportRefused {
                reason: ReportRefusalReason::RepeatedRejectedId(id),
                ..
            } if id == first_id
        ));
        assert_eq!(coord.max_stored_refusals_of_job(), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn causal_refusal_at_rejected_cap_returns_capacity_exceeded() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator {
            persisted: super::super::super::persisted::PersistedState::with_max_events(
                InMemoryEventLogStore::new(),
                symbiote_event_log::EventCapacity::const_new::<5>(),
            ),
            catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            worker: MockWorker::default(),
            env: RepeatOnceEnv::default(),
            policy: SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            contexts: ContextStore::<String>::new(),
            context_sink: crate::NoopContextSink,
            artifacts: crate::InMemoryArtifactStore::new(),
            pending_reports: VecDeque::new(),
            pending_dispatch_failure: None,
            job_watches: crate::job_watch::JobWatches::new(),
            cancel_terminal_deadlines: BTreeMap::new(),
            session_binding: None,
            session_initial_context_id: None,
            run_salt: None,
            worker_sync: crate::job_watch::WorkerSync::Done,
            worker_was_bound: false,
            persisted_report_metadata: BTreeMap::new(),
            persisted_reports: BTreeMap::new(),
            stored_refusals: BTreeMap::new(),
            spare_report_event_id: None,
        };
        drop(coord.start_session(SessionId::const_new::<805>(), wf, Context::empty(), tag).ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        let j1 = JobId::const_new::<1>();
        // Admit Started at worker seq 10 so a later report at worker seq 9 fails causal monotonicity.
        coord.env.override_next_worker_id =
            Some(EventId::try_new(crate::WORKER_PRODUCER.as_u16(), 10).ok()?);
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);

        // Fill all 5 rejected slots using Reconciled reports (seq 1..=5).
        for _ in 0..5 {
            coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
            assert_eq!(coord.tick().ok()?.kind(), TickKind::ReportRefused);
        }

        // InDoubt is domain-valid for Running j1, so refusal_with_contexts returns None,
        // then EventLog rejects it as NonMonotonicProducerCause at full rejected capacity.
        coord.env.override_next_worker_id =
            Some(EventId::try_new(crate::WORKER_PRODUCER.as_u16(), 9).ok()?);
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reconcile_unacked_covers_mismatched_queue_and_queued_capped_numbered_report() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<806>(), wf, Context::empty(), tag).ok()?);
        drop(coord.tick().ok()?);
        drop(coord.tick().ok()?);
        let j1 = JobId::const_new::<1>();

        // 1) Unsequenced held InDoubt while pending_reports holds both a sequenced report
        //    and a different unsequenced report for j1.
        coord.pending_reports.push_back(super::super::super::PendingWorkerReport::new(
            WorkerReport::Started { job: j1 },
            Some(JobReportSeq::const_new::<1>()),
            crate::job_watch::ReportOrigin::Polled,
        ));
        coord.pending_reports.push_back(super::super::super::PendingWorkerReport::new(
            WorkerReport::Reconciled { job: j1 },
            None,
            crate::job_watch::ReportOrigin::Polled,
        ));
        let binding = coord.session_binding()?;
        let mut unseq_worker = OrderedWorkerPort::new(DurableMockWorker::default());
        unseq_worker.bind_session_with_context(binding, &Context::empty()).ok()?;
        unseq_worker.inner_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(
            unseq_worker.inner_mut().poll_durable_report(),
            Some(WorkerReport::InDoubt { job: j1 })
        );
        *coord.worker_mut() = unseq_worker;
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        assert_eq!(coord.tick().ok()?.kind(), TickKind::ReportRefused);
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        // Reconcile back to Running, fail j1, and saturate late-notification cap (16).
        let mut seq = 2u64;
        let mut push_seq = |w: &mut OrderedWorkerPort<DurableMockWorker, String>,
                            report: WorkerReport<String>| {
            let s = JobReportSeq::try_from_u64(seq)?;
            seq += 1;
            w.enqueue_sequenced_report(SequencedWorkerReport { seq: s, report }).ok()
        };
        push_seq(coord.worker_mut(), WorkerReport::Reconciled { job: j1 })?;
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        push_seq(
            coord.worker_mut(),
            WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError },
        )?;
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        for idx in 0..symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB {
            push_seq(
                coord.worker_mut(),
                WorkerReport::LateNotification { job: j1, detail: format!("late-{idx}") },
            )?;
            assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        }

        // 3) Queue an older pending report for j1 alongside a held sequenced capped LateNotification.
        coord.pending_reports.push_back(super::super::super::PendingWorkerReport::new(
            WorkerReport::Reconciled { job: j1 },
            None,
            crate::job_watch::ReportOrigin::Polled,
        ));
        let next_seq = JobReportSeq::try_from_u64(seq)?;
        let after_seq = JobReportSeq::try_from_u64(seq + 1)?;
        let mut seq_worker = OrderedWorkerPort::new(DurableMockWorker::default());
        seq_worker.bind_session_with_context(binding, &Context::empty()).ok()?;
        seq_worker.restore_job_seq(j1, next_seq);
        seq_worker
            .enqueue_sequenced_report(SequencedWorkerReport {
                seq: next_seq,
                report: WorkerReport::LateNotification {
                    job: j1,
                    detail: "capped-behind-older".to_owned(),
                },
            })
            .ok()?;
        assert_eq!(
            seq_worker.poll_durable_report(),
            Some(WorkerReport::LateNotification {
                job: j1,
                detail: "capped-behind-older".to_owned(),
            })
        );
        *coord.worker_mut() = seq_worker;
        // Tick 1 settles the older Reconciled refusal while retaining the sequenced capped report.
        assert_eq!(coord.tick().ok()?.kind(), TickKind::ReportRefused);
        // Tick 2 drops the capped sequenced LateNotification and persists its cursor.
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Idle);
        assert_eq!(coord.store().job_report_cursor(j1), Some(JobReportCursor::Next(after_seq)));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Default)]
struct FailingCompositeEnv {
    inner: DeterministicEnv,
    fail_scope: bool,
    fail_coord_event: bool,
    override_coord_event: Option<EventId>,
}

impl crate::RuntimeEnv for FailingCompositeEnv {
    fn next_event_id(
        &mut self,
        producer: symbiote_event_log::ProducerId,
    ) -> Result<EventId, crate::EnvError> {
        if producer == crate::COORDINATOR_PRODUCER {
            if self.fail_coord_event {
                self.fail_coord_event = false;
                return Err(crate::EnvError::EventSeqExhausted(producer));
            }
            if let Some(id) = self.override_coord_event.take() {
                return Ok(id);
            }
        }
        self.inner.next_event_id(producer)
    }

    fn next_job_id(&mut self) -> Result<JobId, crate::EnvError> {
        self.inner.next_job_id()
    }

    fn next_scope_id(&mut self) -> Result<symbiote_kernel::ScopeInstanceId, crate::EnvError> {
        if self.fail_scope {
            self.fail_scope = false;
            return Err(crate::EnvError::ScopeIdExhausted);
        }
        self.inner.next_scope_id()
    }

    fn next_revision_id(&mut self) -> Result<symbiote_kernel::RevisionId, crate::EnvError> {
        self.inner.next_revision_id()
    }

    fn diagnostic_timestamp(&self) -> DiagnosticTimestamp {
        self.inner.diagnostic_timestamp()
    }

    fn advance_past_state(&mut self, view: &ExecutionView<'_>) {
        self.inner.advance_past_state(view);
    }
}

#[derive(Debug, Default)]
struct TransientFailContextSink {
    fail_next: bool,
}

impl crate::ContextStoreSink<String> for TransientFailContextSink {
    fn persist_context(
        &mut self,
        _id: symbiote_context::ContextId,
        _context: &Context<String>,
    ) -> Result<(), StoreError> {
        if self.fail_next {
            self.fail_next = false;
            return Err(StoreError::LockHeld);
        }
        Ok(())
    }

    fn ensure_persisted(
        &mut self,
        _id: symbiote_context::ContextId,
        _context: &Context<String>,
    ) -> Result<(), StoreError> {
        if self.fail_next {
            self.fail_next = false;
            return Err(StoreError::LockHeld);
        }
        Ok(())
    }
}

#[test]
fn enter_ready_composite_propagates_env_and_transient_context_sink_errors() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let child = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let tr = Transition::try_composite(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            child,
        )
        .ok()?;
        let wf = WorkflowNet::try_new(
            PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
            p1,
            p2,
            Vec::new(),
        )
        .ok()?;
        let mut coord = Coordinator::with_context_sink(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            FailingCompositeEnv::default(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
            TransientFailContextSink::default(),
        );
        let init = Context::try_new(vec!["seed".to_owned()]).ok()?;
        let started = coord.start_session(SessionId::const_new::<807>(), wf, init, tag).ok()?;

        coord.env.fail_scope = true;
        assert_eq!(coord.tick(), Err(RuntimeError::Env(crate::EnvError::ScopeIdExhausted)));

        coord.env.fail_coord_event = true;
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Env(crate::EnvError::EventSeqExhausted(crate::COORDINATOR_PRODUCER)))
        );

        // Non-AcceptedCompositeEntered failure on EnterComposite propagates directly.
        coord.env.override_coord_event = Some(started.id());
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Refused {
                id: started.id(),
                refusal: Refusal::RepeatedAcceptedId(started.id()),
            })
        );

        // Transient store error on context persistence propagates without rejecting composite entry.
        coord.context_sink.fail_next = true;
        assert_eq!(coord.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn coordinator_helper_guards_reject_missing_context_unknown_job_and_full_log() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        coord.persisted = super::super::super::persisted::PersistedState::with_max_events(
            InMemoryEventLogStore::new(),
            symbiote_event_log::EventCapacity::const_new::<1>(),
        );
        let init = Context::try_new(vec!["seed".to_owned()]).ok()?;
        drop(coord.start_session(SessionId::const_new::<808>(), wf, init, tag).ok()?);

        // Missing initial context causes derive_session_identity to fail closed with None.
        assert!(
            super::super::super::derive_session_identity(
                coord.view(),
                &ContextStore::<String>::new(),
            )
            .is_none()
        );

        // Unknown job in submit_and_dispatch fails closed with KernelError::UnknownJob.
        let missing = JobId::const_new::<9999>();
        assert_eq!(
            coord.submit_and_dispatch(missing),
            Err(RuntimeError::Kernel(KernelError::UnknownJob(missing)))
        );

        // Coordinator command fails closed when event log capacity is already reached.
        assert_eq!(coord.pause_admissions(), Err(RuntimeError::EventLogCapacityExceeded));
        assert_eq!(
            coord.apply_coordinator_command(symbiote_kernel::Command::PauseAdmissions),
            Err(RuntimeError::EventLogCapacityExceeded)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
