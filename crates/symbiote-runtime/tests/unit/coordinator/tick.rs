use super::*;

struct SizeLimitedStore {
    inner: InMemoryEventLogStore,
    fail_next_failure_persist: bool,
}

impl EventLogStore for SizeLimitedStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &crate::AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if matches!(event.payload(), Fact::JobSucceeded { .. }) {
            return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
        }
        if self.fail_next_failure_persist && matches!(event.payload(), Fact::JobFailed { .. }) {
            self.fail_next_failure_persist = false;
            return Err(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.inner.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[test]
fn record_too_large_on_succeeded_fact_retires_cleanly_across_transient_fallback_fault() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            SizeLimitedStore {
                inner: InMemoryEventLogStore::new(),
                fail_next_failure_persist: true,
            },
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: None,
        });
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            }))
        );
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        let fallback = coord.tick().ok()?;
        assert!(matches!(
            fallback,
            TickOutcome::Progressed(ref acc)
                if acc.id() == EventId::try_new(2, 2).ok()?
                    && matches!(
                        acc.payload(),
                        Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                            if *job == j1
                    )
        ));
        assert_eq!(coord.view().admission_count(), 0);
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct TransientFallbackStore {
    inner: InMemoryEventLogStore,
    fail_next_failure: bool,
}

impl EventLogStore for TransientFallbackStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &crate::AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if matches!(event.payload(), Fact::JobSucceeded { .. }) {
            return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
        }
        if self.fail_next_failure && matches!(event.payload(), Fact::JobFailed { .. }) {
            self.fail_next_failure = false;
            return Err(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            });
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.inner.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[test]
fn transient_fallback_retry_preserves_uncommitted_event_id_at_final_local_seq() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut max_env = DeterministicEnv::new();
        max_env.set_producer_next_seq(
            WORKER_PRODUCER,
            symbiote_event_log::LocalSeq::const_new::<9_223_372_036_854_775_806>(),
        );
        let mut coord = Coordinator::new(
            TransientFallbackStore { inner: InMemoryEventLogStore::new(), fail_next_failure: true },
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            max_env,
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: None,
        });
        assert_eq!(
            coord.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            }))
        );
        let final_fallback = coord.tick().ok()?;
        assert!(matches!(
            final_fallback,
            TickOutcome::Progressed(ref acc)
                if acc.id() == EventId::try_new(2, 9_223_372_036_854_775_807).ok()?
                    && matches!(
                        acc.payload(),
                        Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                            if *job == j1
                    )
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Default, Clone)]
struct TokenCancelWorker {
    inner: DurableMockWorker,
    cancel_tokens: Vec<(JobId, EventId)>,
}

impl WorkerPort<String> for TokenCancelWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        self.inner.dispatch(job)
    }

    fn send_cancel(&mut self, job: JobId, signal: crate::CancelSignal) {
        if let crate::CancelSignal::Requested(cancel_event) = signal {
            self.cancel_tokens.push((job, cancel_event));
        }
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
fn rejects_mismatched_cancel_acks_without_wedging_job() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            TokenCancelWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<87>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().inner.reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let cancel_ev = coord.request_cancel(j1).ok()?.id();
        assert_eq!(coord.worker().cancel_tokens, vec![(j1, cancel_ev)]);

        // 1. Wrong cancel_event token is refused with CancelRequestMismatch without wedging j1.
        let wrong_ev = EventId::try_new(1, 1).ok()?;
        coord
            .worker_mut()
            .inner
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: wrong_ev });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // 2. Matching token transitions Running -> CancelObserved, and recovery
        //    reconciles an unacknowledged matching token idempotently while
        //    redelivering the exact cancel_event token.
        let matching = WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev };
        coord.worker_mut().inner.reports.push_back(matching.clone());
        let mut w_unacked = coord.worker().clone();
        assert_eq!(w_unacked.poll_durable_report(), Some(matching));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));

        w_unacked.cancel_tokens.clear();
        let rec = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            w_unacked,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec.worker().unacknowledged_report(), None);
        assert_eq!(rec.worker().cancel_tokens, vec![(j1, cancel_ev)]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn capped_late_notifications_drop_in_bounded_batches_while_premature_still_refuses() {
    use symbiote_kernel::{LateNotificationCount, MAX_LATE_NOTIFICATIONS_PER_JOB};

    use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            FloodDurableWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Premature late notification on a Running job still refuses cleanly.
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::LateNotification { job: j1, detail: "too early".to_owned() });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        // Unknown job late notification still refuses cleanly.
        coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
            job: JobId::const_new::<99>(),
            detail: "unknown".to_owned(),
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        let rejected_before_flood = coord.view().event_log().rejected().len();
        assert_eq!(rejected_before_flood, 2);

        // Transition j1 to Failed.
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Push cap + MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 5 notifications.
        let excess = MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 5;
        let cap = MAX_LATE_NOTIFICATIONS_PER_JOB;
        for idx in 0..(cap + excess) {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j1,
                detail: format!("late-{idx}"),
            });
        }

        for _ in 0..cap {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        assert_eq!(coord.view().late_notification_count(j1), Some(LateNotificationCount::MAX));
        let accepted_at_cap = coord.view().event_log().accepted().len();

        // One tick drops exactly MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK and yields Idle.
        let acked_before_drop = coord.worker().acked;
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert_eq!(
            coord.worker().acked - acked_before_drop,
            MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK
        );
        assert_eq!(coord.worker().reports.len(), 5);
        assert_eq!(coord.view().event_log().accepted().len(), accepted_at_cap);
        assert_eq!(coord.view().event_log().rejected().len(), rejected_before_flood);

        // Next tick drains the remaining 5 capped notifications cleanly.
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert_eq!(coord.worker().reports.len(), 0);
        assert_eq!(coord.worker().unacked, None);

        // Recovery with a lingering unacknowledged capped LateNotification acknowledges it.
        let mut rec_worker = FloodDurableWorker::new();
        rec_worker.session = coord.worker().session;
        rec_worker.unacked =
            Some(WorkerReport::LateNotification { job: j1, detail: "recovered-excess".to_owned() });
        let mut recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            rec_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.tick(), Ok(TickOutcome::Idle));
        assert_eq!(recovered.worker().unacked, None);
        assert_eq!(recovered.view().event_log().accepted().len(), accepted_at_cap);
        assert_eq!(recovered.view().event_log().rejected().len(), rejected_before_flood);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn session_wide_late_notification_cap_drops_excess_across_jobs_without_log_growth() {
    use symbiote_kernel::{MAX_LATE_NOTIFICATIONS_PER_JOB, SessionLateNotificationCount};

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            FloodDurableWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<414>(), wf, Context::empty(), tag).ok()?);
        // Create 9 retired jobs via InDoubt -> RetryEvidence -> RetryJob.
        let mut current = JobId::const_new::<1>();
        let mut retired = Vec::new();
        for step in 1u64..=9 {
            if step == 1 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            drop(coord.mark_in_doubt(current).ok()?);
            let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(step)?);
            let ev_id = coord.record_retry_evidence(current, ev).ok()?.id();
            drop(coord.retry_job(current, ev_id).ok()?);
            retired.push(current);
            current = JobId::try_from_u64(step + 1)?;
        }
        // Fill the session-wide cap (8 * 64 = 512) across the first 8 retired jobs.
        for &job in &retired[..8] {
            for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                    job,
                    detail: format!("late-{idx}"),
                });
            }
            for _ in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
        }
        assert_eq!(
            coord.view().session_late_notification_count(),
            SessionLateNotificationCount::MAX
        );
        let accepted_at_cap = coord.view().event_log().accepted().len();
        let rejected_at_cap = coord.view().event_log().rejected().len();

        // 9th retired job has 0 per-job late notifications, yet Coordinator drops them
        // cleanly without writing to accepted or rejected EventLog entries!
        assert_eq!(
            coord.view().late_notification_count(retired[8]),
            Some(symbiote_kernel::LateNotificationCount::ZERO)
        );
        for idx in 0..5 {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: retired[8],
                detail: format!("session-capped-{idx}"),
            });
        }
        let acked_before = coord.worker().acked;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.worker().acked - acked_before, 5);
        assert_eq!(coord.view().event_log().accepted().len(), accepted_at_cap + 1);
        assert_eq!(coord.view().event_log().rejected().len(), rejected_at_cap);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn drop_budget_exhaustion_with_schedulable_created_job_returns_resumable_blocked() {
    use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

    use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            FloodDurableWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<415>(), wf, Context::empty(), tag).ok()?);
        // Retire j1 via InDoubt -> RetryEvidence -> RetryJob, leaving j2 in Created.
        let j1 = JobId::const_new::<1>();
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(coord.mark_in_doubt(j1).ok()?);
        let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
        let ev_id = coord.record_retry_evidence(j1, ev).ok()?.id();
        drop(coord.retry_job(j1, ev_id).ok()?);
        for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j1,
                detail: format!("fill-{idx}"),
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        // Queue exactly MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK excess notifications
        // while replacement j2 is admissible in Created.
        for idx in 0..MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j1,
                detail: format!("flood-{idx}"),
            });
        }
        let acked_before = coord.worker().acked;
        let first = coord.tick().ok()?;
        assert!(
            matches!(first, TickOutcome::Blocked(counts) if counts.queued().as_usize() == 1),
            "expected resumable Blocked with queued replacement job, got {first:?}"
        );
        assert_eq!(
            coord.worker().acked - acked_before,
            MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK
        );
        // Subsequent tick submits replacement j2 cleanly.
        let second = coord.tick().ok()?;
        assert_eq!(second.kind(), TickKind::Progressed);
        assert_eq!(
            coord.view().job(JobId::const_new::<2>()).map(JobRecord::phase),
            Some(JobPhase::Submitted)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn excess_retry_evidence_drops_bounded_without_exhausting_rejected_capacity() {
    use symbiote_kernel::{MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::with_rejected_limits(
                symbiote_event_log::EventCapacity::const_new::<1>(),
                1024,
            ),
            InMemoryPatternCatalog::new(),
            FloodDurableWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            coord
                .start_session(SessionId::const_new::<416>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Queue 18 distinct typed RetryEvidence reports followed by a healthy Reconciled.
        for idx in 1u64..=18 {
            let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(idx)?);
            coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence });
        }
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });

        for _ in 0..MAX_RETRY_EVIDENCE_PER_JOB {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        assert_eq!(coord.view().retry_evidence_count(j1), Some(RetryEvidenceCount::MAX));

        // Next tick drops excess reports 17 and 18 under the drop budget without consuming
        // the single rejected slot, and processes the healthy Reconciled report cleanly.
        let acked_before = coord.worker().acked;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(coord.worker().acked - acked_before, 3);
        assert_eq!(coord.view().event_log().rejected().len(), 0);

        // Also verify excess RetryEvidence on a cancel_requested InDoubt job drops cleanly.
        let mut cancelled = Coordinator::new(
            InMemoryEventLogStore::with_rejected_limits(
                symbiote_event_log::EventCapacity::const_new::<1>(),
                1024,
            ),
            InMemoryPatternCatalog::new(),
            FloodDurableWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            cancelled
                .start_session(SessionId::const_new::<417>(), wf, Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(cancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(cancelled.request_cancel(j1).ok()?);
        cancelled.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(cancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        for idx in 1u64..=3 {
            let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(idx)?);
            cancelled
                .worker_mut()
                .reports
                .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
        }
        assert_eq!(cancelled.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(cancelled.view().event_log().rejected().len(), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reconcile_capped_late_notification_counts_toward_per_tick_drop_cap() {
    use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

    use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            FloodDurableWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j1,
                detail: format!("fill-{idx}"),
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        // 1 unacknowledged capped notification + 1,024 queued must drop only 1,024 total.
        {
            let w = coord.worker_mut();
            w.unacked =
                Some(WorkerReport::LateNotification { job: j1, detail: "reconcile-1".to_owned() });
            for idx in 0..MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                w.reports.push_back(WorkerReport::LateNotification {
                    job: j1,
                    detail: format!("queued-{idx}"),
                });
            }
        }
        let acked_before = coord.worker().acked;
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert_eq!(
            coord.worker().acked - acked_before,
            MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK
        );
        assert_eq!(coord.worker().reports.len(), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

pub(in crate::coordinator) fn make_flood_split_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let (p_in, p_a, p_b, p_out, p_term) = (
        PlaceId::const_new::<1>(),
        PlaceId::const_new::<2>(),
        PlaceId::const_new::<3>(),
        PlaceId::const_new::<4>(),
        PlaceId::const_new::<5>(),
    );
    let t_split = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_in, None)],
        vec![p_a, p_b],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let t_main = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p_a, None)],
        vec![p_out],
        CapabilityId::const_new::<2>(),
    )
    .ok()?;
    let t_side = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p_b, None)],
        vec![p_term],
        CapabilityId::const_new::<3>(),
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p_in, p_a, p_b, p_out, p_term], vec![t_split, t_main, t_side])
        .ok()?;
    WorkflowNet::try_new(net, p_in, p_out, vec![p_term]).ok()
}

#[test]
fn buffered_cancel_ack_committed_after_worker_replacement_reconciles_orphan() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<142>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_event = coord.request_cancel(j1).ok()?.id();
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
        // Fail persistence of CancelAcknowledged once so it stays in pending_report.
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // Replace worker with an empty same-session worker, restore store, then tick.
        let binding = coord.session_binding()?;
        let mut empty_worker = DurableMockWorker::default();
        assert_eq!(empty_worker.bind_session(binding), Ok(()));
        *coord.worker_mut() = empty_worker;
        coord.store_mut().fail_accept = false;

        // Tick 1 commits buffered CancelAcknowledged -> CancelObserved and registers orphan.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
        // Tick 2 (without another worker_mut) reconciles unowned orphan to Cancelled.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(coord.view().admission_count(), 0);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn buffered_reconciled_committed_after_worker_swap_reconciles_unowned_running_job() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<88>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        let mut w1 = coord.worker().clone();
        w1.unacked = Some(WorkerReport::Reconciled { job: j1 });
        let w2 = DurableMockWorker::default();
        assert_eq!(w2.job_ownership(j1), WorkerJobOwnership::Unknown);
        let mut rec = Coordinator::try_recover_with_context_sink(
            coord.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            w1,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
            crate::event_store::NoopContextSink,
        )
        .ok()?;
        *rec.worker_mut() = w2;

        // Tick 1 commits buffered Reconciled -> Running and registers j1 as recovered.
        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        // Tick 2 detects w2 does not own j1 and reconciles Running -> InDoubt.
        assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn drop_budget_exhaustion_reports_completed_when_session_already_completed() {
    use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

    use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let (j1, j2, j3) =
            (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
        let mut coord = make_coordinator(4);
        drop(
            coord
                .start_session(
                    SessionId::const_new::<91>(),
                    make_flood_split_wf()?,
                    Context::empty(),
                    tag,
                )
                .ok()?,
        );
        // Create + submit + finish split job j1.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["split".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Create + submit main (j2) and side (j3).
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        // Fail side job j3 and saturate its late-notification cap.
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j3, reason: FailureKind::TimedOut });
        for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j3,
                detail: format!("cap-{idx}"),
            });
        }
        // Complete main job j2 so root exits and all scopes drain.
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["main-ok".to_owned()],
            expansion: None,
        });
        for _ in 0..(4 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        assert!(coord.view().is_root_exited());
        assert!(coord.view().is_all_scopes_drained());

        // Flood exactly MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK excess notifications.
        for idx in 0..MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j3,
                detail: format!("flood-{idx}"),
            });
        }
        let outcome = coord.tick().ok()?;
        assert_eq!(outcome.kind(), TickKind::Completed);
        assert_eq!(outcome, TickOutcome::Completed(coord.view().root_exit_tokens()));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn finished_session_late_notification_flood_drains_without_idle() {
    use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

    use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let (j1, j2, j3) =
            (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
        let mut coord = make_coordinator(4);
        drop(
            coord
                .start_session(
                    SessionId::const_new::<93>(),
                    make_flood_split_wf()?,
                    Context::empty(),
                    tag,
                )
                .ok()?,
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["split".to_owned()],
            expansion: None,
        });
        for _ in 0..6 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j3, reason: FailureKind::TimedOut });
        for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j3,
                detail: format!("cap-{idx}"),
            });
        }
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["main-ok".to_owned()],
            expansion: None,
        });
        for _ in 0..(4 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        assert!(coord.view().is_root_exited());
        assert!(coord.view().is_all_scopes_drained());

        let accepted_before = coord.store().accepted().len();
        let rejected_before = coord.store().load_snapshot().ok()?.rejected.len();
        let expected_tokens = coord.view().root_exit_tokens();
        let flood_count = 2 * MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 100;
        assert!(flood_count > 2_000);
        for idx in 0..flood_count {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j3,
                detail: format!("flood-{idx}"),
            });
        }

        let mut ticks = 0usize;
        let mut idle_outcomes = 0usize;
        for _ in 0..8 {
            if coord.worker().reports.is_empty() {
                break;
            }
            let before_len = coord.worker().reports.len();
            let outcome = coord.tick().ok()?;
            ticks += 1;
            let expected_after =
                before_len.saturating_sub(MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK);
            assert_eq!(coord.worker().reports.len(), expected_after);
            if outcome == TickOutcome::Idle {
                idle_outcomes += 1;
            }
            assert_eq!(outcome, TickOutcome::Completed(expected_tokens.clone()));
        }
        assert!(coord.worker().reports.is_empty());
        assert_eq!(ticks, 3);
        assert_eq!(idle_outcomes, 0);
        assert_eq!(coord.tick(), Ok(TickOutcome::Completed(expected_tokens)));
        assert_eq!(coord.store().accepted().len(), accepted_before);
        assert_eq!(coord.store().load_snapshot().ok()?.rejected.len(), rejected_before);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flood_drop_ceiling_does_not_mark_recovered_running_job_in_doubt() {
    use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

    use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;

    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let (j1, j2, j3) =
            (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
        let mut before = make_coordinator(4);
        drop(
            before
                .start_session(
                    SessionId::const_new::<90>(),
                    make_flood_split_wf()?,
                    Context::empty(),
                    tag,
                )
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        before.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        for _ in 0..6 {
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        before
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j3, reason: FailureKind::CapabilityError });
        for _ in 0..3 {
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
            before.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j3,
                detail: format!("fill-{idx}"),
            });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        let mut flood_worker = MockWorker::default();
        for idx in 0..(MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + 20) {
            flood_worker.reports.push_back(WorkerReport::LateNotification {
                job: j3,
                detail: format!("flood-{idx}"),
            });
        }
        flood_worker.reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: None,
        });

        let mut recovered = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            flood_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;

        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(recovered.view().job(j2).map(JobRecord::phase), Some(JobPhase::Running));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.view().job(j2).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn refused_worker_report_at_rejected_cap_is_dropped_and_acknowledged() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();

        // Capacity 4 accepted AND 4 rejected: after StartSession + CreateJob + SubmitJob
        // (3 accepted), 4 refused reports fill max_rejected while accepted still has room.
        let mut coord = Coordinator {
            persisted: super::super::super::PersistedState::with_max_events(
                InMemoryEventLogStore::new(),
                symbiote_event_log::EventCapacity::const_new::<4>(),
            ),
            catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            worker: FloodDurableWorker::new(),
            env: DeterministicEnv::new(),
            policy: SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            contexts: ContextStore::<String>::new(),
            context_sink: super::super::super::NoopContextSink,
            artifacts: crate::InMemoryArtifactStore::new(),
            pending_reports: VecDeque::new(),
            pending_dispatch_failure: None,
            recovered_jobs: BTreeSet::new(),
            cancel_terminal_deadlines: BTreeMap::new(),
            owned_jobs: BTreeSet::new(),
            session_binding: None,
            session_initial_context_id: None,
            run_salt: None,
            needs_cancel_redelivery: false,
            worker_was_bound: false,
            worker_replaced_fresh: false,
            persisted_report_metadata: BTreeMap::new(),
            persisted_reports: BTreeMap::new(),
            stored_refusals: BTreeMap::new(),
            spare_report_event_id: None,
        };
        drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().event_log().len(), 3);

        let invalid = WorkerReport::Reconciled { job: j1 };
        for _ in 0..4 {
            coord.worker_mut().reports.push_back(invalid.clone());
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        }
        assert_eq!(coord.view().event_log().rejected().len(), 4);
        let acked_at_cap = coord.worker().acked;

        // 5th invalid report is dropped and acknowledged instead of wedging at the cap.
        coord.worker_mut().reports.push_back(invalid);
        assert!(matches!(
            coord.tick(),
            Ok(TickOutcome::ReportDropped {
                job,
                cause: crate::ReportDropCause::RefusalNotStored {
                    limit: crate::RefusalLimit::Log,
                    ..
                },
            }) if job == j1
        ));
        assert_eq!(coord.worker().acked, acked_at_cap + 1);
        assert_eq!(coord.worker().unacked, None);
        assert!(coord.pending_reports.is_empty());
        assert_eq!(coord.view().event_log().rejected().len(), 4);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn worker_replacement_preserves_distinct_unacknowledged_success_report() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();

        // 1. Durable recovery with old snapshot retaining Started(1), swapped for a
        //    newer snapshot retaining Succeeded(1) before ticking.
        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            FloodDurableWorker::new(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(before.start_session(SessionId::const_new::<91>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        let mut old_snap = FloodDurableWorker::new();
        old_snap.session = before.worker().session;
        let bogus_ev = EventId::try_new(9, 1).ok()?;
        old_snap.unacked =
            Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev });

        let mut newer_snap = FloodDurableWorker::new();
        newer_snap.session = before.worker().session;
        newer_snap.unacked = Some(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["fresh-ok".to_owned()],
            expansion: None,
        });

        let mut recovered = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            old_snap,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;

        *recovered.worker_mut() = newer_snap.clone();
        // Tick 1 flushes old_snap's preserved unresolved CancelAcknowledged (refused)
        // without acknowledging newer_snap's distinct Succeeded report.
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert!(recovered.worker().unacked.is_some());
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));

        // 2. Non-durable pending_report (Started(1)) refused after swapping in a durable
        //    worker retaining Succeeded(1) must NOT acknowledge Succeeded(1).
        let mut recovered2 = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::new(),
            newer_snap,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        recovered2.pending_reports.push_front(super::super::super::PendingWorkerReport::new(
            WorkerReport::Started { job: j1 },
            None,
            false,
        ));

        assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert!(recovered2.worker().unacked.is_some());
        assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(recovered2.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn multi_swap_preserves_distinct_unresolved_replacement_reports_across_persist_failure() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = make_flood_split_wf()?;
        let (j1, j2, j3) =
            (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<96>(), wf, Context::empty(), tag).ok()?);
        // Finish split job j1 so parallel branches j2 and j3 are both Running.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["split".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Worker 1 retains j2 Succeeded and hits a transient persist failure.
        coord.worker_mut().unacked = Some(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["w1-j2".to_owned()],
            expansion: None,
        });
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

        // Swap 1: Worker 2 retains distinct unresolved j3 Succeeded while persist still fails.
        let w2 = DurableMockWorker {
            session: coord.worker().session,
            unacked: Some(WorkerReport::Succeeded {
                job: j3,
                outcome: tag,
                context_delta: vec!["w2-j3".to_owned()],
                expansion: None,
            }),
            ..DurableMockWorker::default()
        };
        *coord.worker_mut() = w2;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

        // Swap 2: Worker 3 is empty; both j2 and j3 reports MUST survive and flush in FIFO order.
        let w3 =
            DurableMockWorker { session: coord.worker().session, ..DurableMockWorker::default() };
        *coord.worker_mut() = w3;
        coord.store_mut().fail_accept = false;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reconciled_then_swapped_running_job_and_captured_cancel_observed_register_orphans() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();

        // 1. Reconciled -> Running on owning worker, then swapped to pre-bound unowning worker.
        let mut coord = make_running_durable_session(SessionId::const_new::<97>(), "g")?;
        coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        let prebound_empty =
            DurableMockWorker { session: coord.worker().session, ..DurableMockWorker::default() };
        *coord.worker_mut() = prebound_empty;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

        // 2. Replacement worker brings an unacknowledged CancelAcknowledged while unowned.
        let mut cancel_coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            cancel_coord
                .start_session(SessionId::const_new::<98>(), wf, Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        cancel_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_event = cancel_coord.request_cancel(j1).ok()?.id();

        let unowned_with_ack = DurableMockWorker {
            session: cancel_coord.worker().session,
            unacked: Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event }),
            ..DurableMockWorker::default()
        };
        *cancel_coord.worker_mut() = unowned_with_ack;
        // Tick 1 captures + commits CancelAcknowledged -> CancelObserved and registers orphan.
        assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            cancel_coord.view().job(j1).map(JobRecord::phase),
            Some(JobPhase::CancelObserved)
        );
        // Tick 2 reconciles unowned CancelObserved -> Cancelled.
        assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(cancel_coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn displaced_worker_succeeded_fact_fences_stale_replacement_worker_before_poll() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<99>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let stale_worker = coord.worker().clone();

        // Displaced worker's Succeeded hits transient persist error and buffers.
        coord.worker_mut().unacked = Some(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: None,
        });
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

        // Swap in stale_worker (still owning j1) and clear persist fault.
        *coord.worker_mut() = stale_worker;
        coord.store_mut().fail_accept = false;
        assert_eq!(coord.worker().cancelled, Vec::new());
        // Tick commits displaced Succeeded and immediately fences j1 on stale_worker.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(coord.worker().cancelled, vec![j1]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct ConfigurableTokenWorker {
    session: WorkerSessionSlot,
    unacked: Option<WorkerReport<String>>,
}

impl WorkerPort<String> for ConfigurableTokenWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Ok(())
    }
    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}
    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }
    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.unacked.take()
    }
    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.unacked.clone()
    }
    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked.clone()
    }
    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
            self.unacked = None;
        }
    }
    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }
    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }
    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
    }
    impl_unit_retaining_worker_tail!(String);
}

#[test]
fn pending_mismatched_cancel_ack_remains_refused_across_worker_swap() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            ConfigurableTokenWorker { session: WorkerSessionSlot::new(), unacked: None },
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<101>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().unacked = Some(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(coord.request_cancel(j1).ok()?);

        // Worker emits mismatched CancelAcknowledged token; persist fails transiently.
        let wrong_ev = EventId::try_new(9, 1).ok()?;
        coord.worker_mut().unacked =
            Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event: wrong_ev });
        coord.store_mut().fail_reject = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

        // Swap to replacement worker; pending mismatched report MUST still be refused!
        let session = coord.worker().session;
        *coord.worker_mut() = ConfigurableTokenWorker { session, unacked: None };
        coord.store_mut().fail_reject = false;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn acknowledge_pending_report_requires_matching_seq_on_replacement_worker() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            crate::OrderedWorkerPort::new(DurableMockWorker::default()),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<102>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Buffer Started(j1) at seq=1 across a transient persist error.
        let s1 = crate::JobReportSeq::const_new::<1>();
        let s2 = crate::JobReportSeq::const_new::<2>();
        assert_eq!(
            coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: s1,
                report: WorkerReport::Started { job: j1 },
            }),
            Ok(())
        );
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

        // Replacement sequenced worker holds identical Started(j1) payload at seq=2.
        let mut replacement = crate::OrderedWorkerPort::new(DurableMockWorker::default());
        replacement.bind_session_with_context(coord.session_binding()?, &Context::empty()).ok()?;
        replacement.restore_job_cursor(j1, crate::JobReportCursor::Next(s2));
        assert_eq!(
            replacement.enqueue_sequenced_report(crate::SequencedWorkerReport {
                seq: s2,
                report: WorkerReport::Started { job: j1 },
            }),
            Ok(())
        );
        assert_eq!(replacement.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(replacement.unacknowledged_report_seq(), Some(s2));

        *coord.worker_mut() = replacement;
        coord.store_mut().fail_accept = false;
        // Flushing seq=1 MUST NOT acknowledge replacement worker's distinct seq=2 report.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.worker().unacknowledged_report_seq(), Some(s2));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn worker_replacement_preserves_unpersisted_pending_success_across_cancel_and_direct_commands() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        coord.start_session(SessionId::const_new::<92>(), wf, Context::empty(), tag).ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

        // Request cancellation, then deliver Succeeded before cancel ack and fail persist.
        coord.request_cancel(j1).ok()?;
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["won-race".to_owned()],
            expansion: None,
        });
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        assert!(coord.pending_reports.front().is_some());

        // Restore store availability and swap in an empty DurableMockWorker.
        coord.store_mut().fail_accept = false;
        let replacement =
            DurableMockWorker { session: coord.worker().session, ..DurableMockWorker::default() };
        *coord.worker_mut() = replacement;

        // Direct commands must still fail closed with PendingWorkerReport instead of
        // allowing mark_in_doubt / resolve_in_doubt_cancelled to discard the buffered success.
        assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(
            coord.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::PendingWorkerReport(j1))
        );

        // Next tick must persist the buffered Succeeded report and complete the Session.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(in crate::coordinator) struct SizedBytesItem {
    pub(in crate::coordinator) tag: u32,
    pub(in crate::coordinator) bytes: usize,
}

impl symbiote_context::ContextItemBytes for SizedBytesItem {
    fn context_item_bytes(&self) -> usize {
        self.bytes
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        self.tag.feed_canonical_bytes(sink);
        self.bytes.feed_canonical_bytes(sink);
    }
}

#[derive(Debug, Default)]
pub(in crate::coordinator) struct SizedBytesWorker {
    pub(in crate::coordinator) dispatched: Vec<DispatchedJob<SizedBytesItem>>,
    pub(in crate::coordinator) cancelled: Vec<JobId>,
    pub(in crate::coordinator) acked: Vec<JobId>,
    pub(in crate::coordinator) reports: VecDeque<WorkerReport<SizedBytesItem>>,
}

impl WorkerPort<SizedBytesItem> for SizedBytesWorker {
    fn dispatch(&mut self, job: DispatchedJob<SizedBytesItem>) -> Result<(), WorkerError> {
        self.dispatched.push(job);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, _signal: crate::CancelSignal) {
        self.cancelled.push(job);
    }

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<SizedBytesItem>,
    ) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<SizedBytesItem>> {
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<SizedBytesItem>> {
        self.poll_report()
    }

    fn acknowledge_report(&mut self, job: JobId) {
        self.acked.push(job);
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<SizedBytesItem>> {
        None
    }

    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }

    fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
        Ok(())
    }

    impl_unit_retaining_worker_tail!(SizedBytesItem);
}

pub(in crate::coordinator) fn build_side_sibling_workflow()
-> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let (p_in, p_side, p_main, p_term, p_exit) = (
        PlaceId::const_new::<1>(),
        PlaceId::const_new::<2>(),
        PlaceId::const_new::<3>(),
        PlaceId::const_new::<4>(),
        PlaceId::const_new::<5>(),
    );
    let t_split = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_in, None)],
        vec![p_side, p_main],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let t_side = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p_side, None)],
        vec![p_term],
        CapabilityId::const_new::<2>(),
    )
    .ok()?;
    let t_main = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p_main, None)],
        vec![p_exit],
        CapabilityId::const_new::<3>(),
    )
    .ok()?;
    let net = PetriNet::try_new(
        vec![p_in, p_side, p_main, p_term, p_exit],
        vec![t_split, t_side, t_main],
    )
    .ok()?;
    WorkflowNet::try_new(net, p_in, p_exit, vec![p_term]).ok()
}

pub(in crate::coordinator) fn build_side_atomic_fan_in_with_main_workflow()
-> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let (p_in, p_left, p_right, p_left_done, p_right_done, p_main, p_term, p_exit) = (
        PlaceId::const_new::<1>(),
        PlaceId::const_new::<2>(),
        PlaceId::const_new::<3>(),
        PlaceId::const_new::<4>(),
        PlaceId::const_new::<5>(),
        PlaceId::const_new::<6>(),
        PlaceId::const_new::<7>(),
        PlaceId::const_new::<8>(),
    );
    let t_split = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_in, None)],
        vec![p_left, p_right, p_main],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let t_left = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p_left, None)],
        vec![p_left_done],
        CapabilityId::const_new::<2>(),
    )
    .ok()?;
    let t_right = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p_right, None)],
        vec![p_right_done],
        CapabilityId::const_new::<3>(),
    )
    .ok()?;
    let t_join = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p_left_done, None), InputPort::dependency(p_right_done, None)],
        vec![p_term],
        CapabilityId::const_new::<4>(),
    )
    .ok()?;
    let t_main = Transition::try_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p_main, None)],
        vec![p_exit],
        CapabilityId::const_new::<5>(),
    )
    .ok()?;
    let net = PetriNet::try_new(
        vec![p_in, p_left, p_right, p_left_done, p_right_done, p_main, p_term, p_exit],
        vec![t_split, t_left, t_right, t_join, t_main],
    )
    .ok()?;
    WorkflowNet::try_new(net, p_in, p_exit, vec![p_term]).ok()
}

#[test]
fn retires_oversized_worker_report_without_wedging_siblings_or_cancellation() {
    use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

    let checked = (|| -> Option<()> {
        let wf = build_side_sibling_workflow()?;
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            SizedBytesWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::<SizedBytesItem>::new(),
        );
        let seed = Context::try_new(vec![SizedBytesItem {
            tag: 1,
            bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
        }])
        .ok()?;
        drop(coord.start_session(SessionId::const_new::<125>(), wf, seed, tag).ok()?);

        // Run split (j1), then start both side (cap 2) and main (cap 3).
        let j1 = JobId::const_new::<1>();
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        for _ in 0..6 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let side_job =
            coord.worker().dispatched.iter().find(|d| d.input.capability().as_u16() == 2)?.job_id;
        let main_job =
            coord.worker().dispatched.iter().find(|d| d.input.capability().as_u16() == 3)?.job_id;

        coord.worker_mut().reports.push_back(WorkerReport::Started { job: side_job });
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: main_job });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: side_job,
            outcome: tag,
            context_delta: vec![SizedBytesItem { tag: 2, bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1 }],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let ctx_len_before = coord.contexts().len();
        let side_acks_before = coord.worker().acked.iter().filter(|&&job| job == side_job).count();
        let retired = coord.tick().ok()?;
        assert!(matches!(
            retired,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                        if *job == side_job
                )
        ));
        assert!(coord.pending_reports.is_empty());
        assert_eq!(coord.contexts().len(), ctx_len_before);
        assert_eq!(
            coord.worker().acked.iter().filter(|&&job| job == side_job).count(),
            side_acks_before + 1
        );

        // Sibling cancellation is NOT blocked by PendingWorkerReport!
        let mut cancel_branch = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            SizedBytesWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert!(cancel_branch.request_cancel(main_job).is_ok());

        // Healthy sibling completes and the session finishes cleanly.
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: main_job,
            outcome: tag,
            context_delta: vec![SizedBytesItem { tag: 3, bytes: 16 }],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn retires_oversized_atomic_fan_in_without_wedging_healthy_sibling_or_recovery() {
    use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

    let checked = (|| -> Option<()> {
        let wf = build_side_atomic_fan_in_with_main_workflow()?;
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            SizedBytesWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            ContextStore::<SizedBytesItem>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<126>(), wf, Context::empty(), tag).ok()?);

        let mut join_rejected = false;
        let mut completed = false;
        for _ in 0..48 {
            match coord.tick().ok()? {
                TickOutcome::Progressed(acc) => match acc.payload() {
                    Fact::JobSubmitted { job, .. } => {
                        let cap = coord.view().job(*job)?.capability.as_u16();
                        let delta = match cap {
                            2 => vec![SizedBytesItem {
                                tag: 2,
                                bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
                            }],
                            3 => vec![SizedBytesItem {
                                tag: 3,
                                bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
                            }],
                            _ => vec![SizedBytesItem { tag: u32::from(cap), bytes: 8 }],
                        };
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job: *job });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: *job,
                            outcome: tag,
                            context_delta: delta,
                            expansion: None,
                        });
                    }
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                        if coord.view().job(*job)?.capability.as_u16() == 4 =>
                    {
                        join_rejected = true;
                    }
                    _ => {}
                },
                TickOutcome::Completed(_) => {
                    completed = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(join_rejected);
        assert!(completed);
        assert!(coord.worker().dispatched.iter().all(|d| d.input.capability().as_u16() != 4));
        let recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            SizedBytesWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert!(recovered.view().is_root_exited());
        assert!(recovered.view().is_all_scopes_drained());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn build_recovered_running_oversized_history(
    tag: GuardTag,
) -> Option<(InMemoryEventLogStore, ContextStore<SizedBytesItem>)> {
    use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;
    use symbiote_event_log::Proposal;
    use symbiote_kernel::{Command, ExecutionState};

    let wf = build_side_atomic_fan_in_with_main_workflow()?;
    let mut contexts = ContextStore::<SizedBytesItem>::new();
    let c1 = contexts.intern(Context::empty()).ok()?;
    let c2 = contexts
        .intern(
            Context::try_new(vec![SizedBytesItem {
                tag: 1,
                bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
            }])
            .ok()?,
        )
        .ok()?;
    let (j1, j2, j3, j4, j5) = (
        JobId::const_new::<1>(),
        JobId::const_new::<2>(),
        JobId::const_new::<3>(),
        JobId::const_new::<4>(),
        JobId::const_new::<5>(),
    );
    let mut state = ExecutionState::new();
    let mut store = InMemoryEventLogStore::new();
    let mut seq = 1u64;
    let mut apply = |cmd: Command| -> Option<()> {
        let eid = EventId::try_new(1, seq).ok()?;
        seq += 1;
        let acc = state.apply_with_contexts(Proposal::new(eid, cmd), &contexts).ok()?;
        store.persist_accepted(&acc).ok()?;
        Some(())
    };
    apply(Command::StartSession {
        session: SessionId::const_new::<127>(),
        workflow: wf,
        initial_context_id: c1,
        entry_outcome: tag,
        run_salt: None,
    })?;
    for (job, tr, out) in [
        (j1, TransitionId::const_new::<1>(), c1),
        (j2, TransitionId::const_new::<2>(), c2),
        (j3, TransitionId::const_new::<3>(), c2),
    ] {
        apply(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition: tr,
            selected_indices: vec![0],
        })?;
        apply(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        apply(Command::MarkRunning { job })?;
        apply(Command::ReportSuccess {
            job,
            outcome: tag,
            output_context_id: out,
            proposed_expansion: None,
        })?;
    }
    for (job, tr, picks) in [
        (j4, TransitionId::const_new::<4>(), vec![0, 0]),
        (j5, TransitionId::const_new::<5>(), vec![0]),
    ] {
        apply(Command::CreateJob {
            scope: ROOT_SCOPE_ID,
            job,
            transition: tr,
            selected_indices: picks,
        })?;
        apply(Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None })?;
        apply(Command::MarkRunning { job })?;
    }
    Some((store, contexts))
}

#[test]
fn retires_recovered_running_job_with_oversized_derived_input_without_stranding() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j4 = JobId::const_new::<4>();
        let j5 = JobId::const_new::<5>();
        let (store, contexts) = build_recovered_running_oversized_history(tag)?;

        let mut worker = SizedBytesWorker::default();
        worker.reports.push_back(WorkerReport::Succeeded {
            job: j4,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        let mut coord = Coordinator::recover(
            store,
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            contexts,
        )
        .ok()?;

        let acks_before = coord.worker().acked.iter().filter(|&&j| j == j4).count();
        let retired = coord.tick().ok()?;
        assert!(matches!(
            retired,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                        if *job == j4
                )
        ));
        assert!(coord.pending_reports.is_empty());
        assert_eq!(coord.worker().acked.iter().filter(|&&j| j == j4).count(), acks_before + 1);

        // Sibling cancellation is not blocked by PendingWorkerReport.
        let mut cancel_branch = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            SizedBytesWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert!(cancel_branch.request_cancel(j5).is_ok());

        // Healthy sibling completes and the session drains cleanly.
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j5,
            outcome: tag,
            context_delta: vec![SizedBytesItem { tag: 5, bytes: 8 }],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn composite_rejection_reason_maps_all_store_error_variants() {
    let checked = (|| -> Option<()> {
        let ev_id = EventId::try_new(1, 1).ok()?;
        assert_eq!(
            TestCoord::composite_rejection_reason_for_store_error(&StoreError::RecordTooLarge {
                actual: 10,
                limit: 5
            }),
            Some(CompositeEntryRejectionReason::RecordTooLarge)
        );
        assert_eq!(
            TestCoord::composite_rejection_reason_for_store_error(&StoreError::InvalidRecord(
                crate::InvalidRecordReason::SerializationFailed
            )),
            Some(CompositeEntryRejectionReason::InvalidRecord)
        );
        let unsupported = crate::domain::FormatVersion::decode_optional(
            crate::domain::PersistedArtifactKind::EventLog,
            Some(9),
        )
        .err()?;
        for non_record in [
            StoreError::DuplicateEvent(ev_id),
            StoreError::UnsupportedFormatVersion(unsupported),
            StoreError::CapacityExceeded {
                resource: crate::StoreCapacityResource::RejectedEvents,
                limit: 1,
            },
            StoreError::UnsupportedOperation(crate::StoreUnsupportedOperation::JobReportCursor),
            StoreError::CausalViolation(crate::StoreCausalViolation::InvalidCausalEvent {
                id: ev_id,
                kind: crate::StoreCausalRefusalKind::MissingCause,
            }),
            StoreError::ContextIntegrity(crate::StoreContextIntegrityError::MissingDurableContext(
                symbiote_context::ContextId::const_new::<1>(),
            )),
            StoreError::CorruptLog {
                artifact: crate::PersistedArtifactKind::EventLog,
                reason: crate::CorruptLogReason::MalformedJson,
                line: None,
            },
            StoreError::InvalidPath(crate::StorePathError::EmptyPath),
            StoreError::Poisoned(crate::StoreKind::EventLog),
            StoreError::IdentityLost(crate::StoreIdentityTarget::LogFile),
            StoreError::RollbackFailed {
                primary: None,
                phase: crate::StoreRollbackPhase::DirectorySync,
            },
            StoreError::LockHeld,
            StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            },
        ] {
            assert_eq!(TestCoord::composite_rejection_reason_for_store_error(&non_record), None);
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct CompositeFaultStore {
    inner: InMemoryEventLogStore,
    fail_composite_with: Option<StoreError>,
}

impl EventLogStore for CompositeFaultStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &crate::AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if matches!(event.payload(), Fact::CompositeEntered { .. })
            && let Some(err) = self.fail_composite_with.take()
        {
            return Err(err);
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.inner.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[test]
fn composite_entry_maps_store_errors_and_falls_back_on_record_too_large() {
    let checked = (|| -> Option<()> {
        let wf = control_only_composite_workflow()?;
        let tag = GuardTag::const_new::<1>();

        // 1) CompositeEntered RecordTooLarge falls back to RejectCompositeEntry.
        let mut too_large = Coordinator::new(
            CompositeFaultStore {
                inner: InMemoryEventLogStore::new(),
                fail_composite_with: Some(StoreError::RecordTooLarge { actual: 100, limit: 50 }),
            },
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            too_large
                .start_session(SessionId::const_new::<101>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        let rejected = too_large.tick().ok()?;
        assert!(matches!(
            rejected,
            TickOutcome::Progressed(ref acc)
                if matches!(
                    acc.payload(),
                    Fact::CompositeEntryRejected {
                        reason: CompositeEntryRejectionReason::RecordTooLarge,
                        ..
                    }
                )
        ));

        // 2) CompositeEntered Backend propagates Err(RuntimeError::Store).
        let mut backend = Coordinator::new(
            CompositeFaultStore {
                inner: InMemoryEventLogStore::new(),
                fail_composite_with: Some(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::StorageFull,
                }),
            },
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            backend
                .start_session(SessionId::const_new::<102>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(
            backend.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::StorageFull,
            }))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn composite_entry_propagates_context_sink_backend_error() {
    struct BackendFailSink;

    impl crate::event_store::ContextStoreSink<String> for BackendFailSink {
        fn persist_context(
            &mut self,
            _id: symbiote_context::ContextId,
            _context: &Context<String>,
        ) -> Result<(), StoreError> {
            Err(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            })
        }
    }

    let checked = (|| -> Option<()> {
        let wf = control_only_composite_workflow()?;
        let tag = GuardTag::const_new::<1>();
        let init_ctx = Context::try_new(vec!["seed".to_owned()]).ok()?;
        let mut seeded_store = InMemoryEventLogStore::new();
        let mut seeded_ctx = ContextStore::<String>::new();
        let init_id = seeded_ctx.intern(init_ctx).ok()?;
        let mut state = symbiote_kernel::ExecutionState::new();
        let start_ev = EventId::try_new(1, 1).ok()?;
        let proposal = symbiote_event_log::Proposal::new(
            start_ev,
            symbiote_kernel::Command::StartSession {
                session: SessionId::const_new::<103>(),
                workflow: wf,
                initial_context_id: init_id,
                entry_outcome: tag,
                run_salt: None,
            },
        );
        drop(
            state
                .apply_with_contexts_and_persist(proposal, &seeded_ctx, |d| match d {
                    Ok(acc) => seeded_store.persist_accepted(acc),
                    Err((id, r)) => seeded_store.persist_rejected(id, &r.to_string()),
                })
                .ok()?,
        );
        let mut rec_sink = Coordinator::try_recover_with_context_sink(
            seeded_store,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            seeded_ctx,
            BackendFailSink,
        )
        .ok()?;
        assert_eq!(
            rec_sink.tick(),
            Err(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            }))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

struct DuplicateOnceStore {
    inner: InMemoryEventLogStore,
    fail_other_dup: bool,
    duplicate_next: bool,
}

impl EventLogStore for DuplicateOnceStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        self.persist_accepted_with_metadata(event, &crate::AcceptedReportMetadata::default())
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if self.fail_other_dup && matches!(event.payload(), Fact::JobRunning { .. }) {
            self.fail_other_dup = false;
            if let Ok(other) = EventId::try_new(99, 99) {
                return Err(StoreError::DuplicateEvent(other));
            }
        }
        if self.duplicate_next && matches!(event.payload(), Fact::JobRunning { .. }) {
            self.duplicate_next = false;
            return Err(StoreError::DuplicateEvent(event.id()));
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        self.inner.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[test]
fn duplicate_event_on_worker_report_clears_cached_event_id_and_retries_cleanly() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            DuplicateOnceStore {
                inner: InMemoryEventLogStore::new(),
                fail_other_dup: true,
                duplicate_next: true,
            },
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<104>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))));
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn capped_late_flood_with_ready_structural_work_breaks_into_structural_progress() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t3 = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2, p3, p4], vec![t1, t2, t3]).ok()?;
        let wf = WorkflowNet::try_new(net, p1, p4, Vec::new()).ok()?;

        let mut coord = make_coordinator(4);
        drop(coord.start_session(SessionId::const_new::<105>(), wf, Context::empty(), tag).ok()?);
        // Run Job 1 to completion, then Job 2 to Failed + fill its late cap while t3 is
        // still ready to materialize (so session diagnosis is Idle with ready structural
        // work!).
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        // Materialize ONLY t2 (j2), leaving t3 ready as structural work; submit + fail j2.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        // Submit j2 via apply_coordinator_command? No: t3 would materialize first on normal
        // tick! Instead, test a 2-step sequence where j1 fails? No, after j1 fails nothing
        // is ready. So materialize BOTH j2 and j3: actually if j2 is Created, tick 1
        // materializes j2, tick 2 materializes j3. Better: use a composite step whose child
        // fails? Even simpler: let t2 be composite and t3 atomic, or complete j1 which
        // leaves p2+p3, tick materializes j2 (t2) while t3 is unmaterialized, then manually
        // advance j2 -> Submitted -> Failed via coordinator commands!
        let j2 = JobId::const_new::<2>();
        assert!(
            coord
                .apply_coordinator_command(symbiote_kernel::Command::SubmitJob {
                    job: j2,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                })
                .is_ok()
        );
        assert!(
            coord
                .apply_coordinator_command(symbiote_kernel::Command::ReportFailure {
                    job: j2,
                    reason: FailureKind::CapabilityError,
                })
                .is_ok()
        );
        for i in 0..symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB {
            assert!(
                coord
                    .apply_coordinator_command(symbiote_kernel::Command::RecordLateNotification {
                        job: j2,
                        detail: format!("late-{i}"),
                    },)
                    .is_ok()
            );
        }
        assert!(coord.has_ready_structural_work());
        for i in 0..crate::coordinator::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j2,
                detail: format!("excess-{i}"),
            });
        }
        // After dropping MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK capped reports,
        // diagnosis is Idle && has_ready_structural_work() == true, so tick breaks out and
        // materializes t3!
        let progressed = coord.tick().ok()?;
        assert!(matches!(
            progressed,
            TickOutcome::Progressed(ref acc)
                if matches!(acc.payload(), Fact::JobCreated { .. })
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn covers_capped_retry_evidence_and_uncorrelated_cancel_ack_and_refused_command_paths() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let unknown_job = JobId::const_new::<99>();
        let mut coord = make_coordinator(1);
        drop(coord.start_session(SessionId::const_new::<106>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // is_capped_retry_evidence: unknown job and non-InDoubt (Submitted) job return false.
        let retry_ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<4>());
        assert!(!crate::coordinator::is_capped_retry_evidence(
            coord.view(),
            &WorkerReport::<String>::RetryEvidence { job: unknown_job, evidence: retry_ev },
        ));
        assert!(!crate::coordinator::is_capped_retry_evidence(
            coord.view(),
            &WorkerReport::<String>::RetryEvidence { job: j1, evidence: retry_ev },
        ));

        // translate_worker_report translates CancelAcknowledged with its exact cancel_event.
        let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        let mut contexts = coord.contexts().clone();
        let mut sink = crate::event_store::NoopContextSink;
        let probe_ev = EventId::try_new(1, 77).ok()?;
        assert_eq!(
            crate::coordinator::translate_worker_report(
                &coord.persisted,
                &catalog,
                &mut contexts,
                &mut sink,
                &WorkerReport::<String>::CancelAcknowledged { job: j1, cancel_event: probe_ev },
            ),
            Ok((
                symbiote_kernel::Command::AcknowledgeCancel { job: j1, cancel_event: probe_ev },
                None,
            ))
        );
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // apply_coordinator_command_with_id domain refusal returns RuntimeError::Refused.
        let bad_ev = EventId::try_new(1, 500).ok()?;
        let refused = coord.apply_coordinator_command_with_id(
            bad_ev,
            symbiote_kernel::Command::MarkRunning { job: unknown_job },
        );
        assert!(matches!(refused, Err((RuntimeError::Refused { .. }, _))));

        // Fill rejected-ID capacity to hit Refusal::CapacityExceeded on both
        // apply_coordinator_command and apply_coordinator_command_with_id.
        let mut full_store = InMemoryEventLogStore::new();
        for seq in 1..=(symbiote_event_log::DEFAULT_MAX_REJECTED as u64) {
            full_store.persist_rejected(EventId::try_new(9, seq).ok()?, "cap").ok()?;
        }
        let mut full_coord = Coordinator::try_recover(
            full_store,
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        )
        .ok()?;
        assert_eq!(
            full_coord.apply_coordinator_command(symbiote_kernel::Command::MarkRunning {
                job: unknown_job,
            }),
            Err(RuntimeError::EventLogCapacityExceeded)
        );
        let cap_ev = EventId::try_new(1, 900).ok()?;
        assert!(matches!(
            full_coord.apply_coordinator_command_with_id(
                cap_ev,
                symbiote_kernel::Command::MarkRunning { job: unknown_job },
            ),
            Err((RuntimeError::EventLogCapacityExceeded, _))
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn has_ready_structural_work_detects_pending_expansion_composite_entry_and_composite_exit() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        // 1) Ready composite entry & ready composite exit.
        let comp_wf = control_only_composite_workflow()?;
        let mut comp = make_coordinator(1);
        drop(
            comp.start_session(SessionId::const_new::<108>(), comp_wf, Context::empty(), tag)
                .ok()?,
        );
        assert!(comp.has_ready_structural_work());
        // Enter composite, materialize child job, submit, start, succeed -> ready composite exit!
        assert_eq!(comp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(comp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(comp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        comp.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        comp.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        });
        assert_eq!(comp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(comp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(comp.view().ready_composite_exits().len(), 1);
        assert!(comp.has_ready_structural_work());

        // 2) Pending expansion.
        let seq_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let splice_child = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        let mut exp = make_coordinator(1);
        drop(exp.start_session(SessionId::const_new::<109>(), seq_wf, Context::empty(), tag).ok()?);
        assert_eq!(exp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(exp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        exp.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        exp.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: Some(ExpansionProposal::Inline(splice_child)),
        });
        assert_eq!(exp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(exp.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(exp.view().pending_expansions().len(), 1);
        assert!(exp.has_ready_structural_work());

        // 3) enter_ready_composite propagates non-AcceptedCompositeEntered refusal error
        // when the composite command is refused by the kernel (e.g., duplicate scope ID).
        let comp_wf2 = control_only_composite_workflow()?;
        let mut stale = make_coordinator(1);
        drop(
            stale
                .start_session(SessionId::const_new::<110>(), comp_wf2, Context::empty(), tag)
                .ok()?,
        );
        let ready = stale.view().ready_composite_entries().into_iter().next()?;
        // Enter once via tick so the token is consumed, then call enter_ready_composite
        // with a colliding scope or stale ready transition.
        assert_eq!(stale.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let err = stale.enter_ready_composite(ready);
        assert!(err.is_err());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Default)]
struct ClockedWorker {
    now: Option<symbiote_kernel::EpochMillis>,
    deadline: Option<symbiote_kernel::EpochMillis>,
    owned: BTreeSet<JobId>,
    cancelled: Vec<JobId>,
    reports: VecDeque<WorkerReport<String>>,
}

impl WorkerPort<String> for ClockedWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        let _ = self.owned.insert(job.job_id);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, _signal: crate::CancelSignal) {
        self.cancelled.push(job);
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        self.poll_report()
    }

    fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: JobId) {}

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
        None
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.owned.contains(&job) {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn next_job_deadline(
        &self,
        _target: crate::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        self.deadline
    }

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        self.now
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        None
    }

    fn retention_state(&self) -> crate::WorkerRetentionState {
        crate::WorkerRetentionState::Clean
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        crate::verify_worker_session_binding(
            self.session_binding(),
            self.retention_state(),
            expected,
        )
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
        crate::verify_worker_session_context_match(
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

    fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: crate::JobReportCursor) {}

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[crate::SteeringGuidance]) {}
}

type ClockedCoord = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    ClockedWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn make_clocked_cancel_observed_coord(
    session: SessionId,
    deadline: symbiote_kernel::EpochMillis,
) -> Option<(ClockedCoord, EventId, EventId)> {
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    let j1 = JobId::const_new::<1>();
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        ClockedWorker {
            now: Some(symbiote_kernel::EpochMillis::from_millis(1_000)),
            deadline: Some(deadline),
            ..ClockedWorker::default()
        },
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    drop(coord.start_session(session, wf, Context::empty(), tag).ok()?);
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    let cancel_ev = coord.request_cancel(j1).ok()?.id();
    coord
        .worker_mut()
        .reports
        .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev });
    let ack_ev = match coord.tick().ok()? {
        TickOutcome::Progressed(accepted) => accepted.id(),
        _ => return None,
    };
    Some((coord, cancel_ev, ack_ev))
}

#[test]
fn terminates_expired_cancel_observed_job_as_timed_out() {
    use symbiote_kernel::{EpochMillis, JobLifecycle};

    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let deadline = EpochMillis::from_millis(5_000);
        let (mut coord, cancel_ev, ack_ev) =
            make_clocked_cancel_observed_coord(SessionId::const_new::<111>(), deadline)?;
        assert_eq!(
            coord.view().job(j1).map(|r| r.lifecycle),
            Some(JobLifecycle::CancelObserved {
                cancel_event: cancel_ev,
                ack_event: ack_ev,
                bounding_deadline: Some(deadline),
            })
        );

        // Before bounding_deadline: job stays CancelObserved and occupies capacity.
        coord.worker_mut().now = Some(EpochMillis::from_millis(4_999));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
        assert_eq!(coord.view().admission_count(), 1);

        // Recover with a FailingStore at deadline: tick propagates the store error
        // without dropping CancelObserved state, then succeeds once store recovers.
        let mut flaky_store = FailingStore::new(false, true, false);
        flaky_store.inner = coord.store().clone();
        let mut flaky_worker = ClockedWorker {
            now: Some(deadline),
            deadline: Some(deadline),
            ..ClockedWorker::default()
        };
        flaky_worker.owned.insert(j1);
        let mut flaky_coord = Coordinator::recover(
            flaky_store,
            InMemoryPatternCatalog::new(),
            flaky_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert!(matches!(flaky_coord.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(
            flaky_coord.view().job(j1).map(JobRecord::phase),
            Some(JobPhase::CancelObserved)
        );

        // At bounding_deadline: Coordinator terminates CancelObserved as Failed(TimedOut),
        // releases admission capacity, and fences the worker.
        coord.worker_mut().now = Some(deadline);
        let cancels_before = coord.worker().cancelled.len();
        let timed_out = coord.tick().ok()?;
        assert!(matches!(
            timed_out,
            TickOutcome::Progressed(ref accepted)
                if matches!(
                    accepted.payload(),
                    Fact::JobFailed { job, reason: FailureKind::TimedOut, .. } if *job == j1
                )
        ));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));
        assert_eq!(coord.view().admission_count(), 0);
        assert!(coord.worker().cancelled.len() > cancels_before);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn prefers_worker_cancelled_report_over_cancel_observed_deadline_expiry() {
    use symbiote_kernel::EpochMillis;

    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let deadline = EpochMillis::from_millis(5_000);
        let (mut coord, _, _) =
            make_clocked_cancel_observed_coord(SessionId::const_new::<112>(), deadline)?;
        coord.worker_mut().now = Some(deadline);
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled });
        let cancelled = coord.tick().ok()?;
        assert!(matches!(
            cancelled,
            TickOutcome::Progressed(ref accepted)
                if matches!(accepted.payload(), Fact::JobCancelled { job, .. } if *job == j1)
        ));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

fn make_clocked_cancel_observed_no_job_deadline(session: SessionId) -> Option<ClockedCoord> {
    use symbiote_kernel::EpochMillis;

    let j1 = JobId::const_new::<1>();
    let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
    let tag = GuardTag::const_new::<1>();
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        ClockedWorker {
            now: Some(EpochMillis::from_millis(1_000)),
            deadline: None,
            ..ClockedWorker::default()
        },
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::new(),
    );
    drop(coord.start_session(session, wf, Context::empty(), tag).ok()?);
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    let cancel_ev = coord.request_cancel(j1).ok()?.id();
    coord
        .worker_mut()
        .reports
        .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev });
    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    Some(coord)
}

#[test]
fn overdue_cancel_observed_without_job_deadline_errors_after_wait_and_accepts_late_terminal() {
    use symbiote_kernel::EpochMillis;

    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let mut coord =
            make_clocked_cancel_observed_no_job_deadline(SessionId::const_new::<113>())?;
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));

        // Before MAX_CANCEL_TERMINAL_WAIT_MILLIS: blocked on both tick and tick_drain_only.
        coord.worker_mut().owned.insert(j1);
        coord.worker_mut().now =
            Some(EpochMillis::from_millis(1_000 + crate::MAX_CANCEL_TERMINAL_WAIT_MILLIS - 1));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Blocked));

        // At MAX_CANCEL_TERMINAL_WAIT_MILLIS: returns CancelTerminalOverdue while keeping
        // Job in CancelObserved and capacity occupied.
        coord.worker_mut().now =
            Some(EpochMillis::from_millis(1_000 + crate::MAX_CANCEL_TERMINAL_WAIT_MILLIS));
        assert_eq!(coord.tick(), Err(RuntimeError::CancelTerminalOverdue(j1)));
        assert_eq!(coord.tick_drain_only(), Err(RuntimeError::CancelTerminalOverdue(j1)));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
        assert_eq!(coord.view().admission_count(), 1);

        // ReportRefused while overdue is not masked and does not move the deadline.
        coord.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged {
            job: j1,
            cancel_event: EventId::try_new(1, 99).ok()?,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(coord.tick(), Err(RuntimeError::CancelTerminalOverdue(j1)));

        // Late terminal report on the overdue coordinator still completes cancellation.
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn overdue_cancel_observed_recovery_starts_fresh_wait_and_unowned_prunes_deadline() {
    use symbiote_kernel::EpochMillis;

    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let coord = make_clocked_cancel_observed_no_job_deadline(SessionId::const_new::<115>())?;

        // Recovery with Owned worker starts a fresh wait window from recovery clock.
        let mut owned_rec_worker = ClockedWorker {
            now: Some(EpochMillis::from_millis(50_000)),
            deadline: None,
            ..ClockedWorker::default()
        };
        owned_rec_worker.owned.insert(j1);
        let mut recovered_owned = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            owned_rec_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_owned.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        recovered_owned.worker_mut().now =
            Some(EpochMillis::from_millis(50_000 + crate::MAX_CANCEL_TERMINAL_WAIT_MILLIS));
        assert_eq!(recovered_owned.tick(), Err(RuntimeError::CancelTerminalOverdue(j1)));

        // Recovery with Unknown ownership reconciles to Cancelled and prunes deadline.
        let unowned_rec_worker = ClockedWorker {
            now: Some(EpochMillis::from_millis(90_000)),
            deadline: None,
            ..ClockedWorker::default()
        };
        let mut recovered_unowned = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            unowned_rec_worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_unowned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(
            recovered_unowned.view().job(j1).map(JobRecord::phase),
            Some(JobPhase::Cancelled)
        );
        assert_eq!(recovered_unowned.tick(), Ok(TickOutcome::Idle));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn overdue_cancel_observed_per_job_deadline_survives_other_job_progress() {
    use symbiote_kernel::EpochMillis;

    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();
        let wf = symbiote_atlas::fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok()?;
        let tag = GuardTag::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            ClockedWorker {
                now: Some(EpochMillis::from_millis(1_000)),
                deadline: None,
                ..ClockedWorker::default()
            },
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<114>(), wf, Context::empty(), tag).ok()?);
        // Complete root split job j1 to enable parallel branches j2 and j3.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["split".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        // Materialize and submit both branch jobs j2 and j3.
        for _ in 0..4 {
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        coord.worker_mut().owned.insert(j2);
        coord.worker_mut().owned.insert(j3);
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_ev = coord.request_cancel(j2).ok()?.id();
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j2, cancel_event: cancel_ev });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Progress on j3 at t=20_000 must not move j2's deadline (31_000).
        coord.worker_mut().now = Some(EpochMillis::from_millis(20_000));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j3,
            outcome: tag,
            context_delta: vec!["j3".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // At t=31_000 (30s after j2's ack, only 11s after j3's progress), j2 is overdue.
        coord.worker_mut().now =
            Some(EpochMillis::from_millis(1_000 + crate::MAX_CANCEL_TERMINAL_WAIT_MILLIS));
        assert_eq!(coord.tick(), Err(RuntimeError::CancelTerminalOverdue(j2)));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
