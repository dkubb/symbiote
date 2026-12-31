use std::collections::VecDeque;

use proptest::prelude::*;
use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_context::{Context, ContextStore};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, ExecutionState, Fact, FailureKind, JobId, JobPhase, RetrySafetyEvidence,
    RetryWitnessId, SessionId,
};
use symbiote_petri::GuardTag;
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{Coordinator, RuntimeError, TickOutcome};
use crate::domain::{
    SessionBinding, TickKind, TickMode, WorkerJobOwnership, WorkerSessionError, WorkerSessionSlot,
};
use crate::env::DeterministicEnv;
use crate::event_store::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};
use crate::worker::{DispatchedJob, WorkerError, WorkerPort, WorkerReport};

#[derive(Default, Clone)]
struct PropDurableWorker {
    session: WorkerSessionSlot,
    reports: VecDeque<WorkerReport<u16>>,
    unacked: Option<WorkerReport<u16>>,
    owned: bool,
}

macro_rules! impl_prop_stateless_worker_tail {
    ($item:ty) => {
        fn poll_durable_report(&mut self) -> Option<WorkerReport<$item>> {
            self.poll_report()
        }
        fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<$item>> {
            None
        }
        fn acknowledge_report(&mut self, _job: symbiote_kernel::JobId) {}
        fn unacknowledged_report(&self) -> Option<WorkerReport<$item>> {
            None
        }
        fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
            None
        }
        fn job_ownership(&self, _job: symbiote_kernel::JobId) -> crate::WorkerJobOwnership {
            crate::WorkerJobOwnership::Unknown
        }
        fn next_job_deadline(
            &self,
            _target: crate::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn session_binding(&self) -> Option<crate::SessionBinding> {
            None
        }
        fn retention_state(&self) -> crate::WorkerRetentionState {
            crate::retention_state_from_unacknowledged(self.unacknowledged_report().is_some())
        }
        fn verify_session_binding(
            &self,
            expected: crate::SessionBinding,
        ) -> Result<(), crate::WorkerSessionError> {
            crate::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }
        fn bind_session(
            &mut self,
            _binding: crate::SessionBinding,
        ) -> Result<(), crate::WorkerSessionError> {
            Ok(())
        }
        fn session_initial_context(&self) -> Option<&symbiote_context::Context<$item>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            expected: crate::SessionBinding,
            initial_context: &symbiote_context::Context<$item>,
        ) -> Result<(), crate::WorkerSessionError> {
            crate::verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.session_binding(),
                self.session_initial_context().is_none_or(|ctx| ctx == initial_context),
                expected,
            )
        }
        fn bind_session_with_context(
            &mut self,
            binding: crate::SessionBinding,
            initial_context: &symbiote_context::Context<$item>,
        ) -> Result<(), crate::WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }
        fn restore_job_report_cursor(
            &mut self,
            _job: symbiote_kernel::JobId,
            _cursor: crate::JobReportCursor,
        ) {
        }
        fn deliver_steering_guidance(
            &mut self,
            _job: symbiote_kernel::JobId,
            _guidance: &[crate::SteeringGuidance],
        ) {
        }
    };
}

macro_rules! impl_prop_retaining_worker_tail {
    ($item:ty) => {
        fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<$item>> {
            None
        }
        fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
            None
        }
        fn next_job_deadline(
            &self,
            _target: crate::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn retention_state(&self) -> crate::WorkerRetentionState {
            crate::retention_state_from_unacknowledged(self.unacknowledged_report().is_some())
        }
        fn verify_session_binding(
            &self,
            expected: crate::SessionBinding,
        ) -> Result<(), crate::WorkerSessionError> {
            crate::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }
        fn session_initial_context(&self) -> Option<&symbiote_context::Context<$item>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            expected: crate::SessionBinding,
            initial_context: &symbiote_context::Context<$item>,
        ) -> Result<(), crate::WorkerSessionError> {
            crate::verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.session_binding(),
                self.session_initial_context().is_none_or(|ctx| ctx == initial_context),
                expected,
            )
        }
        fn bind_session_with_context(
            &mut self,
            binding: crate::SessionBinding,
            initial_context: &symbiote_context::Context<$item>,
        ) -> Result<(), crate::WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }
        fn restore_job_report_cursor(
            &mut self,
            _job: symbiote_kernel::JobId,
            _cursor: crate::JobReportCursor,
        ) {
        }
        fn deliver_steering_guidance(
            &mut self,
            _job: symbiote_kernel::JobId,
            _guidance: &[crate::SteeringGuidance],
        ) {
        }
    };
}

impl WorkerPort<u16> for PropDurableWorker {
    fn dispatch(&mut self, job: DispatchedJob<u16>) -> Result<(), WorkerError> {
        self.owned = true;
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.reports.push_back(WorkerReport::Succeeded {
            job: job.job_id,
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec![job.input.capability().as_u16()],
            expansion: None,
        });
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

    fn producer_provenance(&self, _job: &DispatchedJob<u16>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
        if let Some(rep) = self.unacked.take() {
            return Some(rep);
        }
        self.reports.pop_front()
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<u16>> {
        if let Some(rep) = self.unacked.as_ref() {
            return Some(rep.clone());
        }
        let next = self.reports.pop_front()?;
        self.unacked = Some(next.clone());
        Some(next)
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
            self.unacked = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<u16>> {
        self.unacked.clone()
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.owned
            && (self.unacked.as_ref().is_some_and(|r| r.job_id() == job)
                || self.reports.iter().any(|r| r.job_id() == job))
        {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
    }

    impl_prop_retaining_worker_tail!(u16);
}

#[derive(Default)]
struct TransientFaultStore {
    inner: InMemoryEventLogStore,
    fail_next: bool,
    fail_next_reject: bool,
}

impl EventLogStore for TransientFaultStore {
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
        if self.fail_next {
            self.fail_next = false;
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
        self.persist_rejected_with_cursor(id, reason, None)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if self.fail_next_reject {
            self.fail_next_reject = false;
            return Err(StoreError::Io {
                op: crate::StoreIoOp::WriteFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            });
        }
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

#[derive(Default)]
struct AutoWorker {
    reports: VecDeque<WorkerReport<u16>>,
}

impl WorkerPort<u16> for AutoWorker {
    fn dispatch(&mut self, job: DispatchedJob<u16>) -> Result<(), WorkerError> {
        self.reports.push_back(WorkerReport::Started { job: job.job_id });
        self.reports.push_back(WorkerReport::Succeeded {
            job: job.job_id,
            outcome: GuardTag::const_new::<1>(),
            context_delta: vec![job.input.capability().as_u16()],
            expansion: None,
        });
        Ok(())
    }

    fn send_cancel(&mut self, _job: symbiote_kernel::JobId, _signal: crate::CancelSignal) {}

    fn producer_provenance(&self, _job: &DispatchedJob<u16>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
        self.reports.pop_front()
    }

    impl_prop_stateless_worker_tail!(u16);
}

pub(in crate::coordinator) mod coordinator {
    use super::*;

    proptest! {
        #[test]
        fn completes_any_linear_sequence_and_accumulates_exact_context(
            caps in prop::collection::vec(1u16..=64, 1..=8),
            cap_bound in 1usize..=4,
        ) {
            let cap_ids: Vec<CapabilityId> = caps
                .iter()
                .filter_map(|&raw| CapabilityId::try_from_u16(raw))
                .collect();
            let checked = sequence(cap_ids).ok().zip(Capacity::try_from_usize(cap_bound)).map(
                |(wf, capacity)| {
                    let mut worker = AutoWorker::default();
                    worker.send_cancel(
                        symbiote_kernel::JobId::const_new::<1>(),
                        crate::CancelSignal::FenceRetired,
                    );
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(capacity, CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    let started = coord.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    );
                    let completed = (0..128).find_map(|_| match coord.tick() {
                        Ok(TickOutcome::Completed(toks)) => Some(toks),
                        _ => None,
                    });
                    let final_items = completed
                        .as_ref()
                        .and_then(|toks| toks.first())
                        .and_then(|t| coord.contexts().get(*t.data()))
                        .map(|ctx| ctx.items().to_vec());
                    (started.is_ok(), completed.map(|t| t.len()), final_items)
                },
            );
            prop_assert_eq!(checked, Some((true, Some(1), Some(caps))));
        }

        #[test]
        fn transient_persist_failures_preserve_store_replay_parity(
            caps in prop::collection::vec(1u16..=64, 1..=4),
            fail_start in any::<bool>(),
            fail_step in 0usize..16,
        ) {
            let cap_ids: Vec<CapabilityId> = caps
                .iter()
                .filter_map(|&raw| CapabilityId::try_from_u16(raw))
                .collect();
            let wf_res = sequence(cap_ids);
            prop_assert!(wf_res.is_ok());
            if let Ok(wf) = wf_res {
                let mut coord = Coordinator::new(
                    TransientFaultStore {
                        inner: InMemoryEventLogStore::new(),
                        fail_next: fail_start,
                        fail_next_reject: false,
                    },
                    InMemoryPatternCatalog::new(),
                    AutoWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                prop_assert!(coord.store().load_snapshot().is_ok());
                if let Ok(unused_rej) = EventId::try_new(9, 1) {
                    let mut rej_probe = TransientFaultStore::default();
                    prop_assert_eq!(rej_probe.persist_rejected(unused_rej, "unused"), Ok(()));
                }
                let start = coord.start_session(
                    SessionId::const_new::<1>(),
                    wf.clone(),
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                );
                if fail_start {
                    prop_assert_eq!(
                        start,
                        Err(RuntimeError::Store(StoreError::Io {
                            op: crate::StoreIoOp::WriteFile,
                            kind: crate::StoreIoErrorKind::Interrupted,
                        }))
                    );
                    prop_assert_eq!(coord.view().session_id(), None);
                    prop_assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
                    prop_assert!(
                        coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::empty(),
                                GuardTag::const_new::<1>(),
                            )
                            .is_ok()
                    );
                } else {
                    prop_assert!(start.is_ok());
                }

                let mut completed_tokens = None;
                for step in 0..32 {
                    if step == fail_step {
                        coord.store_mut().fail_next = true;
                    }
                    let accepted_before = coord.view().event_log().accepted().len();
                    let res = coord.tick();
                    match res {
                        Err(_) => {
                            prop_assert_eq!(
                                coord.view().event_log().accepted().len(),
                                accepted_before
                            );
                        }
                        Ok(TickOutcome::Completed(toks)) => {
                            completed_tokens = Some(toks);
                            break;
                        }
                        Ok(_) => {}
                    }
                    let replayed = ExecutionState::replay(coord.store().inner.accepted());
                    prop_assert!(replayed.is_ok());
                    if let Ok(replayed_state) = replayed {
                        prop_assert_eq!(
                            replayed_state.view().event_log().accepted(),
                            coord.view().event_log().accepted()
                        );
                    }
                }

                let final_items = completed_tokens
                    .as_ref()
                    .and_then(|toks| toks.first())
                    .and_then(|t| coord.contexts().get(*t.data()))
                    .map(|ctx| ctx.items().to_vec());
                prop_assert_eq!(completed_tokens.map(|t| t.len()), Some(1));
                prop_assert_eq!(final_items, Some(caps));
                let replayed = ExecutionState::replay(coord.store().inner.accepted());
                prop_assert_eq!(
                    replayed.map(|st| st.view().event_log().accepted().to_vec()),
                    Ok(coord.view().event_log().accepted().to_vec())
                );
            }
        }

        #[test]
        fn recovered_cancel_observed_reconciles_to_cancelled_when_unowned_or_waits_when_owned(
            cap_raw in 1u16..=64,
            retain_worker in any::<bool>(),
        ) {
            let wf_res = CapabilityId::try_from_u16(cap_raw).and_then(|cap| sequence(vec![cap]).ok());
            prop_assert!(wf_res.is_some());
            if let Some(wf) = wf_res {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut before = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    PropDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                prop_assert!(before.start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    Context::empty(),
                    tag,
                ).is_ok());
                prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let Ok(cancel_acc) = before.request_cancel(j1) else {
                    prop_assert!(false, "request_cancel must succeed");
                    return Ok(());
                };
                // Replace queued Succeeded with CancelAcknowledged so Job enters CancelObserved.
                before.worker_mut().reports.clear();
                before
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::CancelAcknowledged {
                        job: j1,
                        cancel_event: cancel_acc.id(),
                    });
                prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                prop_assert_eq!(
                    before.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                    Some(JobPhase::CancelObserved)
                );

                let mut recovered_worker = PropDurableWorker::default();
                if retain_worker {
                    recovered_worker.owned = true;
                    recovered_worker.reports.push_back(WorkerReport::Failed {
                        job: j1,
                        reason: FailureKind::TimedOut,
                    });
                }
                let recovered = Coordinator::recover(
                    before.store().clone(),
                    InMemoryPatternCatalog::new(),
                    recovered_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                );
                prop_assert!(recovered.is_ok());
                if let Ok(mut after) = recovered {
                    let outcome = after.tick();
                    prop_assert_eq!(outcome.as_ref().map(TickOutcome::kind), Ok(TickKind::Progressed));
                    let expected_phase = if retain_worker {
                        JobPhase::Failed
                    } else {
                        JobPhase::Cancelled
                    };
                    prop_assert_eq!(after.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(expected_phase));
                    prop_assert_eq!(after.view().admission_count(), 0);
                    let saw_in_doubt = after
                        .view()
                        .event_log()
                        .accepted()
                        .iter()
                        .any(|acc| matches!(acc.payload(), Fact::JobInDoubt { .. }));
                    prop_assert!(!saw_in_doubt);
                    prop_assert_eq!(
                        ExecutionState::replay(after.store().accepted())
                            .map(|st| st.view().event_log().accepted().to_vec()),
                        Ok(after.view().event_log().accepted().to_vec())
                    );
                }
            }
        }
    }

    mod mark_in_doubt {
        use super::*;

        #[derive(Default)]
        struct PropRejectWorker {
            reject_dispatch: bool,
            reports: VecDeque<WorkerReport<u16>>,
        }

        impl WorkerPort<u16> for PropRejectWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u16>) -> Result<(), WorkerError> {
                if self.reject_dispatch {
                    return Err(WorkerError::DispatchRejected("offline".to_owned()));
                }
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

            fn producer_provenance(&self, _job: &DispatchedJob<u16>) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
                self.reports.pop_front()
            }

            impl_prop_stateless_worker_tail!(u16);
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn enforces_pending_report_ownership_dispatch_and_recovery_cleanup(
                cap_raw in 1u16..=64,
                mark_running_first in any::<bool>(),
            ) {
                let wf_res = CapabilityId::try_from_u16(cap_raw).and_then(|cap| sequence(vec![cap]).ok());
                prop_assert!(wf_res.is_some());
                if let Some(wf) = wf_res {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();

                    // 1. Owned job rejects mark_in_doubt with WorkerStillOwnsJob and completes cleanly.
                    let mut owned = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(owned.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    if mark_running_first {
                        prop_assert_eq!(owned.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    prop_assert_eq!(
                        owned.mark_in_doubt(j1),
                        Err(RuntimeError::WorkerStillOwnsJob(j1))
                    );

                    // 2. Buffered pending_report rejects mark_in_doubt with PendingWorkerReport
                    //    and completes cleanly once retried.
                    let mut pending = Coordinator::new(
                        TransientFaultStore {
                            inner: InMemoryEventLogStore::new(),
                            fail_next: false,
                            fail_next_reject: false,
                        },
                        InMemoryPatternCatalog::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(pending.start_session(
                        SessionId::const_new::<2>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    pending.store_mut().fail_next = true;
                    prop_assert!(matches!(pending.tick(), Err(RuntimeError::Store(_))));
                    prop_assert_eq!(
                        pending.mark_in_doubt(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(pending.tick().map(|o| o.kind()), Ok(TickKind::Completed));

                    // 3. PendingDispatchFailure blocks mark_in_doubt; after crash recovery with
                    //    an unowned worker, mark_in_doubt persists JobInDoubt and removes j1
                    //    from recovered_jobs so Reconciled stays Running.
                    let mut rejecting = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropRejectWorker { reject_dispatch: true, reports: VecDeque::new() },
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(rejecting.start_session(
                        SessionId::const_new::<3>(),
                        wf,
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(rejecting.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert!(matches!(rejecting.tick(), Err(RuntimeError::Worker(_))));
                    prop_assert_eq!(
                        rejecting.mark_in_doubt(j1),
                        Err(RuntimeError::PendingDispatchFailure(j1))
                    );

                    let recovered = Coordinator::recover(
                        rejecting.store().clone(),
                        InMemoryPatternCatalog::new(),
                        PropRejectWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        rejecting.contexts().clone(),
                    );
                    prop_assert!(recovered.is_ok());
                    if let Ok(mut rec) = recovered {
                        let marked = rec.mark_in_doubt(j1);
                        let is_in_doubt = matches!(
                            marked,
                            Ok(ref acc)
                                if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
                        );
                        prop_assert!(is_in_doubt);
                        prop_assert_eq!(rec.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::InDoubt));
                        rec.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                        prop_assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                        prop_assert_eq!(rec.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Running));
                    }
                }
            }
        }
    }

    mod retry_job {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn keeps_not_done_distinct_when_retrying_failed_work(cap_raw in 1u16..=64) {
                let checked = (|| -> Option<()> {
                    let wf = sequence(vec![CapabilityId::try_from_u16(cap_raw)?]).ok()?;
                    let job = JobId::const_new::<1>();
                    let replacement = JobId::const_new::<2>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(), InMemoryPatternCatalog::new(),
                        AutoWorker::default(), DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), GuardTag::const_new::<1>()).ok()?);
                    for _ in 0..2 {
                        assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
                    }
                    coord.worker_mut().reports = VecDeque::from([WorkerReport::InDoubt { job }]);
                    assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
                    assert_eq!(coord.view().job(job)?.phase(), JobPhase::InDoubt);
                    let safety = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                    let evidence = coord.record_retry_evidence(job, safety).ok()?;
                    assert_eq!(coord.view().current_retry_evidence(job), &[evidence.id()]);
                    coord.worker_mut().reports = VecDeque::from([
                        WorkerReport::Reconciled { job },
                        WorkerReport::Failed { job, reason: FailureKind::CapabilityError },
                    ]);
                    assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
                    assert_eq!(coord.view().job(job)?.phase(), JobPhase::Running);
                    assert_eq!(coord.view().current_retry_evidence(job), &[]);
                    let TickOutcome::Progressed(failed) = coord.tick().ok()? else { return None };
                    assert!(!coord.store().accepted_report_metadata(failed.id())?.is_not_done(job));
                    drop(coord.retry_job(job, failed.id()).ok()?);
                    assert_eq!(coord.view().admission_count(), 0);
                    let report = WorkerReport::NotDone { job: replacement };
                    assert!(report.is_terminal());
                    coord.worker_mut().reports = VecDeque::from([report.clone()]);
                    assert_eq!(coord.tick().ok()?.kind(), TickKind::ReportRefused);
                    assert_eq!(coord.view().job(replacement)?.phase(), JobPhase::Created);
                    assert_eq!(coord.tick().ok()?.kind(), TickKind::Progressed);
                    coord.worker_mut().reports = VecDeque::from([report.clone()]);
                    let TickOutcome::Progressed(stop) = coord.tick().ok()? else { return None };
                    let meta = coord.store().accepted_report_metadata(stop.id())?;
                    assert!(meta.is_not_done(replacement));
                    assert!(!meta.is_not_done(job));
                    let recorded = |report| crate::coordinator::is_unacknowledged_report_already_persisted(
                        &coord.persisted, &coord.catalog, &coord.contexts,
                        &std::collections::BTreeMap::new(), &std::collections::BTreeMap::new(), &report,
                    );
                    assert!(recorded(report));
                    assert!(!recorded(WorkerReport::NotDone { job }));
                    assert_eq!(coord.view().job(replacement)?.phase(), JobPhase::Failed);
                    Some(())
                })();
                prop_assert_eq!(checked, Some(()));
            }

            #[test]
            fn blocks_while_pending_report_awaits_flush_and_reconciles_on_tick(
                cap_raw in 1u16..=64,
                witness_raw in 1u64..=10_000,
            ) {
                if let (Some(cap), Some(witness_id)) =
                    (CapabilityId::try_from_u16(cap_raw), RetryWitnessId::try_from_u64(witness_raw))
                    && let Ok(wf) = sequence(vec![cap])
                {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        TransientFaultStore {
                            inner: InMemoryEventLogStore::new(),
                            fail_next: false,
                            fail_next_reject: false,
                        },
                        InMemoryPatternCatalog::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert!(coord.mark_in_doubt(j1).is_ok());
                    let evidence = RetrySafetyEvidence::typed_semantics(witness_id);
                    let recorded = coord.record_retry_evidence(j1, evidence);
                    prop_assert!(recorded.is_ok());
                    if let Ok(ev_acc) = recorded {
                        coord.worker_mut().reports.clear();
                        coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                        coord.store_mut().fail_next = true;
                        prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                        prop_assert_eq!(
                            coord.retry_job(j1, ev_acc.id()),
                            Err(RuntimeError::PendingWorkerReport(j1))
                        );
                        prop_assert_eq!(coord.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::InDoubt));
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Running));
                    }
                }
            }
        }
    }

    mod record_retry_evidence {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn records_any_valid_witness_and_authorizes_retry(
                witness_raw in 1u64..=10_000,
                use_explicit in any::<bool>(),
            ) {
                if let (Ok(wf), Some(witness_id)) = (
                    sequence(vec![CapabilityId::const_new::<1>()]),
                    RetryWitnessId::try_from_u64(witness_raw),
                ) {
                    let evidence = if use_explicit {
                        RetrySafetyEvidence::explicit_policy(witness_id)
                    } else {
                        RetrySafetyEvidence::typed_semantics(witness_id)
                    };
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    prop_assert!(coord.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    ).is_ok());
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let j1 = JobId::const_new::<1>();
                    prop_assert!(coord.mark_in_doubt(j1).is_ok());
                    let recorded = coord.record_retry_evidence(j1, evidence);
                    prop_assert!(recorded.is_ok());
                    if let Ok(acc) = recorded {
                        prop_assert_eq!(coord.view().retry_evidence(j1, acc.id()), Some(&evidence));
                        prop_assert!(coord.retry_job(j1, acc.id()).is_ok());
                    }
                }
            }

            #[test]
            fn blocks_while_pending_report_awaits_flush(
                cap_raw in 1u16..=64,
                witness_raw in 1u64..=10_000,
            ) {
                if let (Some(cap), Some(witness_id)) =
                    (CapabilityId::try_from_u16(cap_raw), RetryWitnessId::try_from_u64(witness_raw))
                    && let Ok(wf) = sequence(vec![cap])
                {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        TransientFaultStore {
                            inner: InMemoryEventLogStore::new(),
                            fail_next: false,
                            fail_next_reject: false,
                        },
                        InMemoryPatternCatalog::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert!(coord.mark_in_doubt(j1).is_ok());
                    coord.worker_mut().reports.clear();
                    coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                    coord.store_mut().fail_next = true;
                    prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    let evidence = RetrySafetyEvidence::typed_semantics(witness_id);
                    prop_assert_eq!(
                        coord.record_retry_evidence(j1, evidence),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Running));
                }
            }
        }
    }

    mod request_cancel {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn blocks_while_premature_cancel_ack_refusal_awaits_flush(
                cap_raw in 1u16..=64,
                delta_item in any::<u16>(),
            ) {
                let wf_res = CapabilityId::try_from_u16(cap_raw).and_then(|cap| sequence(vec![cap]).ok());
                prop_assert!(wf_res.is_some());
                if let Some(wf) = wf_res {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        TransientFaultStore {
                            inner: InMemoryEventLogStore::new(),
                            fail_next: false,
                            fail_next_reject: false,
                        },
                        InMemoryPatternCatalog::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.clear();
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let Ok(bogus_ev) = EventId::try_new(9, 1) else {
                        return Err(TestCaseError::fail("valid bogus EventId"));
                    };
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged {
                            job: j1,
                            cancel_event: bogus_ev,
                        });
                    coord.store_mut().fail_next_reject = true;
                    prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    prop_assert_eq!(
                        coord.request_cancel(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    prop_assert!(coord.request_cancel(j1).is_ok());
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![delta_item],
                        expansion: None,
                    });
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    prop_assert_eq!(coord.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Succeeded));
                }
            }
        }
    }

    mod recover {
        use symbiote_atlas::PatternCatalog;

        use super::*;
        use crate::ExpansionProposal;

        #[derive(Default)]
        struct CancelSpyWorker {
            cancelled: Vec<JobId>,
            reports: VecDeque<WorkerReport<u16>>,
        }

        impl WorkerPort<u16> for CancelSpyWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u16>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, job: JobId, _signal: crate::CancelSignal) {
                self.cancelled.push(job);
            }

            fn producer_provenance(&self, _job: &DispatchedJob<u16>) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
                self.reports.pop_front()
            }

            impl_prop_stateless_worker_tail!(u16);
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn crash_after_failed_report_persist_always_recovers_without_stranding(
                cap_raw in 1u16..=64,
                retain_worker in any::<bool>(),
                fail_on_running in any::<bool>(),
            ) {
                let Some(cap) = CapabilityId::try_from_u16(cap_raw) else {
                    return Err(TestCaseError::fail(format!(
                        "invalid generated CapabilityId {cap_raw}"
                    )));
                };
                let Ok(wf) = sequence(vec![cap]) else {
                    return Err(TestCaseError::fail("sequence workflow construction must succeed"));
                };
                let mut before = Coordinator::new(
                    TransientFaultStore {
                        inner: InMemoryEventLogStore::new(),
                        fail_next: false,
                        fail_next_reject: false,
                    },
                    InMemoryPatternCatalog::new(),
                    PropDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                prop_assert!(
                    before
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok()
                );
                // CreateJob(1), SubmitJob(1).
                prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                if fail_on_running {
                    // Started(1) succeeds, then Succeeded(1) fails store persist.
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                before.store_mut().fail_next = true;
                prop_assert!(matches!(before.tick(), Err(RuntimeError::Store(_))));

                let recovered_worker = if retain_worker {
                    before.worker().clone()
                } else {
                    PropDurableWorker::default()
                };
                let recovered = Coordinator::recover(
                    before.store().inner.clone(),
                    InMemoryPatternCatalog::new(),
                    recovered_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                );
                let mut after = match recovered {
                    Ok(after) => after,
                    Err(err) => {
                        return Err(TestCaseError::fail(format!(
                            "Coordinator::recover must succeed, got {err:?}"
                        )));
                    }
                };
                let j1 = JobId::const_new::<1>();
                if retain_worker {
                    let mut completed = false;
                    for _ in 0..6 {
                        match after.tick() {
                            Ok(TickOutcome::Completed(_)) => {
                                completed = true;
                                break;
                            }
                            Ok(TickOutcome::Progressed(_)) => {}
                            other => {
                                return Err(TestCaseError::fail(format!(
                                    "expected Progressed or Completed during retained recovery, got {other:?}"
                                )));
                            }
                        }
                    }
                    prop_assert!(completed);
                } else {
                    let first = after.tick();
                    prop_assert_eq!(first.map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(
                        after.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::InDoubt)
                    );
                    let evidence = RetrySafetyEvidence::typed_semantics(
                        RetryWitnessId::const_new::<1>(),
                    );
                    after.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
                        job: j1,
                        evidence,
                    });
                    let evidence_tick = after.tick();
                    let Ok(TickOutcome::Progressed(ev)) = evidence_tick else {
                        return Err(TestCaseError::fail(format!(
                            "expected Progressed for RetryEvidence tick, got {evidence_tick:?}"
                        )));
                    };
                    prop_assert!(after.retry_job(j1, ev.id()).is_ok());
                    let mut completed = false;
                    for _ in 0..8 {
                        match after.tick() {
                            Ok(TickOutcome::Completed(_)) => {
                                completed = true;
                                break;
                            }
                            Ok(TickOutcome::Progressed(_)) => {}
                            other => {
                                return Err(TestCaseError::fail(format!(
                                    "expected Progressed or Completed during retried recovery, got {other:?}"
                                )));
                            }
                        }
                    }
                    prop_assert!(completed);
                }
                prop_assert_eq!(
                    ExecutionState::replay(after.store().accepted())
                        .map(|st| st.view().event_log().accepted().to_vec()),
                    Ok(after.view().event_log().accepted().to_vec())
                );
            }

            #[test]
            fn acknowledges_versionless_pattern_ref_after_catalog_advances_to_higher_version(
                v1_raw in 1u16..=30,
                delta in 1u16..=30,
                cap1_raw in 10u16..=100,
                cap_offset in 1u16..=50,
            ) {
                let v2_raw = v1_raw.saturating_add(delta);
                let cap2_raw = cap1_raw.saturating_add(cap_offset);
                if let (Some(v1), Some(v2), Some(cap1), Some(cap2), Ok(pid)) = (
                    symbiote_atlas::PatternVersion::try_from_u16(v1_raw),
                    symbiote_atlas::PatternVersion::try_from_u16(v2_raw),
                    CapabilityId::try_from_u16(cap1_raw),
                    CapabilityId::try_from_u16(cap2_raw),
                    symbiote_atlas::PatternId::try_new("prop/mutable".to_owned()),
                ) && let (Ok(wf), Ok(wf_v1), Ok(wf_v2)) = (
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]),
                    sequence(vec![cap1]),
                    sequence(vec![cap2]),
                ) {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                    prop_assert!(
                        catalog.register(symbiote_atlas::Pattern::new(pid.clone(), v1, wf_v1)).is_ok()
                    );
                    let mut before = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        catalog.clone(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(before.start_session(
                        SessionId::const_new::<77>(),
                        wf,
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let report = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![v1_raw],
                        expansion: Some(ExpansionProposal::PatternRef {
                            id: pid.clone(),
                            version: None,
                        }),
                    };
                    before.worker_mut().reports.clear();
                    before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    before.worker_mut().reports.push_back(report.clone());
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Advance pattern from v1 to v2 before crash recovery.
                    prop_assert!(
                        catalog.register(symbiote_atlas::Pattern::new(pid, v2, wf_v2)).is_ok()
                    );
                    let retained = PropDurableWorker {
                        session: before.worker().session,
                        unacked: Some(report),
                        ..PropDurableWorker::default()
                    };
                    let recovered = Coordinator::recover(
                        before.store().clone(),
                        catalog,
                        retained,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        before.contexts().clone(),
                    );
                    prop_assert!(recovered.is_ok());
                    if let Ok(after) = recovered {
                        prop_assert!(after.worker().unacked.is_none());
                        prop_assert_eq!(after.view().event_log().rejected().len(), 0);
                    }
                }
            }

            #[test]
            fn redelivers_outstanding_cancel_on_every_restart(
                cap_raw in 1u16..=64,
                mark_running in any::<bool>(),
                restarts in 1usize..=3,
            ) {
                let wf_res = CapabilityId::try_from_u16(cap_raw).and_then(|cap| sequence(vec![cap]).ok());
                prop_assert!(wf_res.is_some());
                if let Some(wf) = wf_res {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut before = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(before.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        tag,
                    ).is_ok());
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    if mark_running {
                        before.worker_mut().reports.clear();
                        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                        prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    prop_assert!(before.request_cancel(j1).is_ok());

                    let mut spy = CancelSpyWorker::default();
                    for expected_count in 1..=restarts {
                        let recovered = Coordinator::recover(
                            before.store().clone(),
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            spy,
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            before.contexts().clone(),
                        );
                        prop_assert!(recovered.is_ok());
                        let Ok(mut coord) = recovered else {
                            break;
                        };
                        prop_assert_eq!(coord.worker().cancelled.len(), expected_count);
                        prop_assert!(coord.worker().cancelled.iter().all(|id| *id == j1));
                        spy = core::mem::take(coord.worker_mut());
                    }
                }
            }

            #[test]
            fn redelivers_outstanding_cancel_after_worker_mut_replacement(
                cap_raw in 1u16..=64,
                mark_running in any::<bool>(),
            ) {
                let wf_res = CapabilityId::try_from_u16(cap_raw).and_then(|cap| sequence(vec![cap]).ok());
                prop_assert!(wf_res.is_some());
                if let Some(wf) = wf_res {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        CancelSpyWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            tag,
                        )
                        .is_ok());
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    if mark_running {
                        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                            Some(JobPhase::Running)
                        );
                    } else {
                        prop_assert_eq!(
                            coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                            Some(JobPhase::Submitted)
                        );
                    }
                    prop_assert!(coord.request_cancel(j1).is_ok());
                    prop_assert_eq!(coord.worker().cancelled.as_slice(), &[j1]);

                    // Replacing worker via worker_mut triggers cancel redelivery on next tick.
                    *coord.worker_mut() = CancelSpyWorker::default();
                    prop_assert!(coord.worker().cancelled.is_empty());
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                    prop_assert_eq!(coord.worker().cancelled.as_slice(), &[j1]);
                }
            }

            #[test]
            fn rejects_retained_worker_from_distinct_session_origin(
                sid_a_raw in 1u64..=100,
                sid_b_raw in 1u64..=100,
                goal_a in any::<u16>(),
                goal_b in any::<u16>(),
            ) {
                prop_assume!(sid_a_raw != sid_b_raw || goal_a != goal_b);
                if let (Some(sid_a), Some(sid_b), Ok(wf), Ok(ctx_a), Ok(ctx_b)) = (
                    SessionId::try_from_u64(sid_a_raw),
                    SessionId::try_from_u64(sid_b_raw),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                    Context::try_new(vec![goal_a]),
                    Context::try_new(vec![goal_b]),
                ) {
                    let tag = GuardTag::const_new::<1>();
                    let mut a = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(a.start_session(sid_a, wf.clone(), ctx_a, tag).is_ok());

                    let mut b = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(b.start_session(sid_b, wf, ctx_b, tag).is_ok());

                    let expected_a = a.session_binding();
                    let expected_b = b.session_binding();
                    prop_assert!(expected_a.is_some());
                    prop_assert!(expected_b.is_some());
                    prop_assert_ne!(expected_a, expected_b);

                    let foreign = a.worker().clone();
                    let rec_err = Coordinator::recover(
                        b.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        foreign,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                    );
                    prop_assert_eq!(
                        rec_err.err(),
                        expected_a.map(|actual| RuntimeError::WorkerSessionMismatch {
                            expected: expected_b,
                            actual,
                        })
                    );
                }
            }

            #[test]
            fn retains_verified_provenance_cache_for_any_prefix_depth(
                prefix_steps in 1usize..=5,
            ) {
                let built =
                    crate::coordinator::tests::coordinator::recover::run_prefix_fork_join_to_created_join(
                        prefix_steps,
                    );
                prop_assert!(built.is_some());
                if let Some((store, contexts, join_job, eq_count)) = built {
                    let recovered = Coordinator::recover(
                        store,
                        InMemoryPatternCatalog::new(),
                        crate::coordinator::tests::coordinator::recover::EqCountingWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        contexts,
                    );
                    prop_assert!(recovered.is_ok());
                    if let Ok(mut recovered) = recovered {
                        eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
                        prop_assert_eq!(
                            recovered.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            eq_count.load(core::sync::atomic::Ordering::SeqCst),
                            0
                        );
                        let dispatched = recovered.worker().dispatched.first().cloned();
                        prop_assert!(dispatched.is_some());

                        let unchecked = symbiote_kernel::ExecutionState::replay(
                            recovered.view().event_log().accepted(),
                        );
                        prop_assert!(unchecked.is_ok());
                        if let (Some(dispatched), Ok(unchecked)) = (dispatched, unchecked) {
                            prop_assert_eq!(dispatched.job_id, join_job);
                            eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
                            let unchecked_input = unchecked
                                .derive_effective_input(join_job, recovered.contexts());
                            prop_assert!(
                                eq_count.load(core::sync::atomic::Ordering::SeqCst) > 0
                            );
                            prop_assert_eq!(
                                unchecked_input.ok().map(|i| i.context().clone()),
                                Some(dispatched.input.context().clone())
                            );
                        }
                    }
                }
            }
        }
    }

    mod try_recover {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn returns_foreign_worker_intact_across_any_distinct_run_salts(
                salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                salt_b_raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                prop_assume!(salt_a_raw != salt_b_raw);
                if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                    core::num::NonZeroU64::new(salt_a_raw),
                    core::num::NonZeroU64::new(salt_b_raw),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                ) && let (Ok(salt_a), Ok(salt_b)) = (
                    crate::domain::SessionRunSalt::try_new(nz_a),
                    crate::domain::SessionRunSalt::try_new(nz_b),
                ) {
                    let sid = SessionId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let Ok(mut a) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .with_run_salt(salt_a) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert!(a.start_session(sid, wf.clone(), Context::empty(), tag).is_ok());

                    let Ok(mut b) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .with_run_salt(salt_b) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert!(b.start_session(sid, wf, Context::empty(), tag).is_ok());

                    let binding_a = a.session_binding();
                    let binding_b = b.session_binding();
                    let res = Coordinator::try_recover(
                        b.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        a.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                    );
                    let Err((returned, err)) = res else {
                        prop_assert!(false, "expected mismatch");
                        return Ok(());
                    };
                    prop_assert_eq!(returned.session_binding(), binding_a);
                    prop_assert_eq!(
                        Some(err),
                        binding_a.map(|actual| RuntimeError::WorkerSessionMismatch {
                            expected: binding_b,
                            actual,
                        })
                    );
                }
            }

            #[test]
            fn preserves_unresolved_unacknowledged_success_across_pre_tick_worker_swap(
                raw_sid in 1u64..=1_000,
                cap_raw in 1u16..=64,
            ) {
                if let (Some(sid), Some(cap)) =
                    (SessionId::try_from_u64(raw_sid), CapabilityId::try_from_u16(cap_raw))
                    && let Ok(wf) = sequence(vec![cap])
                {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        TransientFaultStore::default(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                    // Create, submit (auto-queues Started+Succeeded), persist Started.
                    for _ in 0..3 {
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                    }
                    coord.store_mut().fail_next = true;
                    prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    prop_assert!(coord.worker().unacknowledged_report().is_some());

                    let Some(binding) = coord.session_binding() else {
                        prop_assert!(false, "expected session binding");
                        return Ok(());
                    };
                    let Ok(mut recovered) = Coordinator::try_recover_with_context_sink(
                        coord.store().inner.clone(),
                        InMemoryPatternCatalog::new(),
                        coord.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        prop_assert!(false, "recovery must succeed");
                        return Ok(());
                    };

                    let mut empty = PropDurableWorker::default();
                    prop_assert_eq!(empty.bind_session(binding), Ok(()));
                    *recovered.worker_mut() = empty;

                    prop_assert_eq!(
                        recovered.mark_in_doubt(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    prop_assert_eq!(
                        recovered.tick().map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    prop_assert_eq!(
                        recovered.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::Succeeded)
                    );
                    prop_assert_eq!(
                        recovered.tick().map(|o| o.kind()),
                        Ok(TickKind::Completed)
                    );
                }
            }

            #[test]
            fn validation_rejected_requires_exact_evidence_or_consumed_cursor_on_recovery(
                sid in 1u64..1000,
                suffix in "[a-z0-9]{1,8}",
            ) {
                if let (Some(session), Ok(wf), Ok(pid)) = (
                    SessionId::try_from_u64(sid),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                    symbiote_atlas::PatternId::try_new(format!("missing/{suffix}")),
                ) {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let invalid = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![1u16],
                        expansion: Some(crate::ExpansionProposal::PatternRef {
                            id: pid,
                            version: None,
                        }),
                    };
                    // 1. Unsequenced fresh recovery fails closed; hot-swap auto-acknowledges.
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(session, wf, Context::empty(), tag).is_ok());
                    for _ in 0..3 {
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    coord.worker_mut().reports.clear();
                    coord.worker_mut().unacked = Some(invalid.clone());
                    let before_ack = coord.worker().clone();
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Failed));

                    let Ok(mut fresh) = Coordinator::try_recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        before_ack.clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    ) else {
                        return Err(TestCaseError::fail("fresh recovery failed"));
                    };
                    prop_assert!(fresh.worker().unacknowledged_report().is_some());
                    prop_assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                    *coord.worker_mut() = before_ack;
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                    prop_assert_eq!(coord.worker().unacknowledged_report(), None);
                }
            }
        }
    }

    mod try_recover_with_context_sink {
        use super::*;

        #[derive(Debug, Clone, PartialEq, Eq)]
        struct PropCollidingItem(u32);

        impl core::hash::Hash for PropCollidingItem {
            fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                state.write_u8(0);
            }
        }

        impl symbiote_context::ContextItemBytes for PropCollidingItem {
            fn context_item_bytes(&self) -> usize {
                4
            }

            fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                sink(&[0u8]);
            }
        }

        #[derive(Default, Clone)]
        struct PropCollidingWorker {
            reports: VecDeque<WorkerReport<PropCollidingItem>>,
            unacked: Option<WorkerReport<PropCollidingItem>>,
            session: crate::WorkerSessionContextSlot<PropCollidingItem>,
        }

        impl WorkerPort<PropCollidingItem> for PropCollidingWorker {
            fn dispatch(
                &mut self,
                _job: DispatchedJob<PropCollidingItem>,
            ) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

            fn producer_provenance(
                &self,
                _job: &DispatchedJob<PropCollidingItem>,
            ) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<PropCollidingItem>> {
                if let Some(rep) = self.unacked.take() {
                    return Some(rep);
                }
                self.reports.pop_front()
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<PropCollidingItem>> {
                if let Some(rep) = self.unacked.as_ref() {
                    return Some(rep.clone());
                }
                let next = self.reports.pop_front()?;
                self.unacked = Some(next.clone());
                Some(next)
            }

            fn poll_sequenced_report(
                &mut self,
            ) -> Option<crate::SequencedWorkerReport<PropCollidingItem>> {
                None
            }

            fn acknowledge_report(&mut self, job: JobId) {
                if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                    self.unacked = None;
                }
            }

            fn unacknowledged_report(&self) -> Option<WorkerReport<PropCollidingItem>> {
                self.unacked.clone()
            }

            fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
                None
            }

            fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
                WorkerJobOwnership::Unknown
            }

            fn next_job_deadline(
                &self,
                _target: crate::JobDeadlineTarget,
            ) -> Option<symbiote_kernel::EpochMillis> {
                None
            }

            fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
                None
            }

            fn session_binding(&self) -> Option<SessionBinding> {
                self.session.binding()
            }

            fn retention_state(&self) -> crate::WorkerRetentionState {
                crate::retention_state_from_unacknowledged(self.unacknowledged_report().is_some())
            }

            fn verify_session_binding(
                &self,
                expected: SessionBinding,
            ) -> Result<(), WorkerSessionError> {
                crate::verify_worker_session_binding(
                    self.session_binding(),
                    self.retention_state(),
                    expected,
                )
            }

            fn session_initial_context(&self) -> Option<&Context<PropCollidingItem>> {
                self.session.initial_context()
            }

            fn verify_session_binding_with_context(
                &self,
                expected: SessionBinding,
                initial_context: &Context<PropCollidingItem>,
            ) -> Result<(), WorkerSessionError> {
                self.session.verify_with_state(expected, initial_context, self.retention_state())
            }

            fn bind_session_with_context(
                &mut self,
                binding: SessionBinding,
                initial_context: &Context<PropCollidingItem>,
            ) -> Result<(), WorkerSessionError> {
                self.session.bind_or_verify_with_state(
                    binding,
                    initial_context,
                    self.retention_state(),
                )
            }

            fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
                self.session.bind_or_verify_binding_with_state(binding, self.retention_state())
            }

            fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: crate::JobReportCursor) {}

            fn deliver_steering_guidance(
                &mut self,
                _job: JobId,
                _guidance: &[crate::SteeringGuidance],
            ) {
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn rejects_colliding_initial_context_worker_transfer(
                raw_sid in 1u64..=1_000,
                a in any::<u32>(),
                b in any::<u32>(),
            ) {
                prop_assume!(a != b);
                let (Some(sid), Ok(wf), Ok(ctx_a), Ok(ctx_b)) = (
                    SessionId::try_from_u64(raw_sid),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                    Context::try_new(vec![PropCollidingItem(a)]),
                    Context::try_new(vec![PropCollidingItem(b)]),
                ) else {
                    return Err(TestCaseError::fail("valid test inputs"));
                };
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut ca = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    PropCollidingWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<PropCollidingItem>::new(),
                );
                let mut cb = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    PropCollidingWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<PropCollidingItem>::new(),
                );
                prop_assert!(ca.start_session(sid, wf.clone(), ctx_a, tag).is_ok());
                prop_assert!(cb.start_session(sid, wf, ctx_b, tag).is_ok());
                prop_assert_eq!(ca.session_binding(), cb.session_binding());
                let Some(binding) = ca.session_binding() else {
                    return Err(TestCaseError::fail("expected binding"));
                };
                let mut worker_a = ca.worker().clone();
                worker_a.unacked = Some(WorkerReport::Started { job: j1 });
                let err = Coordinator::try_recover_with_context_sink(
                    cb.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker_a,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    cb.contexts().clone(),
                    crate::NoopContextSink,
                )
                .err();
                let is_mismatch = matches!(
                    err,
                    Some((
                        ref returned,
                        RuntimeError::WorkerSessionMismatch {
                            expected: Some(exp),
                            actual: act,
                        }
                    )) if exp == binding && act == binding && returned.unacknowledged_report().is_some()
                );
                prop_assert!(is_mismatch);
            }
        }

        #[derive(Default)]
        struct PropTokenCancelSpy {
            tokens: Vec<(JobId, EventId)>,
            bare_cancels: Vec<JobId>,
        }

        impl WorkerPort<u16> for PropTokenCancelSpy {
            fn dispatch(&mut self, _job: DispatchedJob<u16>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, job: JobId, signal: crate::CancelSignal) {
                match signal {
                    crate::CancelSignal::Requested(cancel_event) => {
                        self.tokens.push((job, cancel_event));
                    }
                    crate::CancelSignal::FenceRetired | crate::CancelSignal::Interrupted => {
                        self.bare_cancels.push(job);
                    }
                }
            }

            fn producer_provenance(&self, _job: &DispatchedJob<u16>) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
                None
            }

            impl_prop_stateless_worker_tail!(u16);
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn distinct_run_salts_separate_identical_restarts_and_preserve_foreign_worker(
                salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                salt_b_raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                prop_assume!(salt_a_raw != salt_b_raw);
                if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                    core::num::NonZeroU64::new(salt_a_raw),
                    core::num::NonZeroU64::new(salt_b_raw),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                ) && let (Ok(salt_a), Ok(salt_b)) = (
                    crate::domain::SessionRunSalt::try_new(nz_a),
                    crate::domain::SessionRunSalt::try_new(nz_b),
                ) {
                    let sid = SessionId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let Ok(mut a) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .with_run_salt(salt_a) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert!(a.start_session(sid, wf.clone(), Context::empty(), tag).is_ok());

                    let Ok(mut b) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .with_run_salt(salt_b) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert!(b.start_session(sid, wf, Context::empty(), tag).is_ok());

                    let binding_a = a.session_binding();
                    let binding_b = b.session_binding();
                    prop_assert_ne!(binding_a, binding_b);

                    let res = Coordinator::try_recover_with_context_sink(
                        b.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        a.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    );
                    let Err((returned, err)) = res else {
                        prop_assert!(false, "expected mismatch");
                        return Ok(());
                    };
                    prop_assert_eq!(returned.session_binding(), binding_a);
                    prop_assert_eq!(
                        Some(err),
                        binding_a.map(|actual| RuntimeError::WorkerSessionMismatch {
                            expected: binding_b,
                            actual,
                        })
                    );
                }
            }

            #[test]
            fn preserves_unresolved_unacknowledged_success_across_pre_tick_worker_swap(
                raw_sid in 1u64..=1_000,
                cap_raw in 1u16..=64,
            ) {
                if let (Some(sid), Some(cap)) =
                    (SessionId::try_from_u64(raw_sid), CapabilityId::try_from_u16(cap_raw))
                    && let Ok(wf) = sequence(vec![cap])
                {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        TransientFaultStore::default(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                    // Create, submit (auto-queues Started+Succeeded), persist Started.
                    for _ in 0..3 {
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                    }
                    coord.store_mut().fail_next = true;
                    prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    prop_assert!(coord.worker().unacknowledged_report().is_some());

                    let Some(binding) = coord.session_binding() else {
                        prop_assert!(false, "expected session binding");
                        return Ok(());
                    };
                    let Ok(mut recovered) = Coordinator::try_recover_with_context_sink(
                        coord.store().inner.clone(),
                        InMemoryPatternCatalog::new(),
                        coord.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        prop_assert!(false, "recovery must succeed");
                        return Ok(());
                    };

                    let mut empty = PropDurableWorker::default();
                    prop_assert_eq!(empty.bind_session(binding), Ok(()));
                    *recovered.worker_mut() = empty;

                    prop_assert_eq!(
                        recovered.mark_in_doubt(j1),
                        Err(RuntimeError::PendingWorkerReport(j1))
                    );
                    prop_assert_eq!(
                        recovered.tick().map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    prop_assert_eq!(
                        recovered.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::Succeeded)
                    );
                    prop_assert_eq!(
                        recovered.tick().map(|o| o.kind()),
                        Ok(TickKind::Completed)
                    );
                }
            }

            #[test]
            fn redelivers_cancel_token_for_failed_after_cancel_observed(
                raw_sid in 1u64..=1_000,
                cap_raw in 1u16..=64,
            ) {
                if let (Some(sid), Some(cap)) =
                    (SessionId::try_from_u64(raw_sid), CapabilityId::try_from_u16(cap_raw))
                    && let Ok(wf) = sequence(vec![cap])
                {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                    for _ in 0..3 {
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                    }
                    let Ok(cancel_acc) = coord.request_cancel(j1) else {
                        prop_assert!(false, "request_cancel must succeed");
                        return Ok(());
                    };
                    coord.worker_mut().reports.clear();
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged {
                            job: j1,
                            cancel_event: cancel_acc.id(),
                        });
                    coord.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j1,
                        reason: FailureKind::TimedOut,
                    });
                    prop_assert_eq!(
                        coord.tick().map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    prop_assert_eq!(
                        coord.tick().map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    prop_assert_eq!(
                        coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::Failed)
                    );

                    let Ok(recovered) = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropTokenCancelSpy::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        prop_assert!(false, "recovery must succeed");
                        return Ok(());
                    };
                    prop_assert_eq!(recovered.worker().tokens.as_slice(), &[(j1, cancel_acc.id())]);
                    prop_assert!(recovered.worker().bare_cancels.is_empty());
                }
            }

            #[test]
            fn fences_superseded_retried_job_via_send_cancel_on_recovery(
                raw_sid in 1u64..=1_000,
                cap_raw in 1u16..=64,
            ) {
                if let (Some(sid), Some(cap)) =
                    (SessionId::try_from_u64(raw_sid), CapabilityId::try_from_u16(cap_raw))
                    && let Ok(wf) = sequence(vec![cap])
                {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<77>());
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                    for _ in 0..3 {
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                    }
                    // Recover with an empty worker, mark InDoubt, authorize retry, and supersede j1.
                    let Ok(mut empty_rec) = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        PropTokenCancelSpy::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        prop_assert!(false, "empty recovery must succeed");
                        return Ok(());
                    };
                    prop_assert!(empty_rec.mark_in_doubt(j1).is_ok());
                    let Ok(ev) = empty_rec.record_retry_evidence(j1, evidence) else {
                        prop_assert!(false, "record_retry_evidence must succeed");
                        return Ok(());
                    };
                    prop_assert!(empty_rec.retry_job(j1, ev.id()).is_ok());
                    prop_assert_eq!(
                        empty_rec.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::Retried)
                    );

                    let Ok(reattached) = Coordinator::try_recover_with_context_sink(
                        empty_rec.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropTokenCancelSpy::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        empty_rec.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        prop_assert!(false, "reattach recovery must succeed");
                        return Ok(());
                    };
                    prop_assert_eq!(reattached.worker().bare_cancels.as_slice(), &[j1]);
                    prop_assert!(reattached.worker().tokens.is_empty());
                }
            }

            #[test]
            fn rejects_any_distinct_hash_colliding_context_delta_on_recovery(
                val_a in any::<u32>(),
                val_b in any::<u32>(),
            ) {
                prop_assume!(val_a != val_b);
                let wf_res = sequence(vec![CapabilityId::const_new::<1>()]);
                prop_assert!(wf_res.is_ok());
                if let Ok(wf) = wf_res {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let rep_a = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![PropCollidingItem(val_a)],
                        expansion: None,
                    };
                    let rep_b = WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![PropCollidingItem(val_b)],
                        expansion: None,
                    };
                    prop_assert_eq!(
                        super::super::super::compute_worker_report_digest(&rep_a),
                        super::super::super::compute_worker_report_digest(&rep_b)
                    );

                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropCollidingWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<PropCollidingItem>::new(),
                    );
                    prop_assert!(
                        coord
                            .start_session(
                                SessionId::const_new::<1>(),
                                wf,
                                Context::empty(),
                                tag
                            )
                            .is_ok()
                    );
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    coord.worker_mut().reports.push_back(rep_a.clone());
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let mut w_other = coord.worker().clone();
                    w_other.unacked = Some(rep_b);
                    let Ok(mut rec_other) = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::new(),
                        w_other,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        prop_assert!(false, "recovery must succeed");
                        return Ok(());
                    };
                    prop_assert!(rec_other.worker().unacknowledged_report().is_some());
                    prop_assert_eq!(
                        rec_other.tick().map(|o| o.kind()),
                        Ok(TickKind::ReportRefused)
                    );

                    let mut w_same = coord.worker().clone();
                    w_same.unacked = Some(rep_a);
                    let Ok(rec_same) = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        w_same,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        prop_assert!(false, "recovery must succeed");
                        return Ok(());
                    };
                    prop_assert_eq!(rec_same.worker().unacknowledged_report(), None);
                }
            }

            #[test]
            fn persisted_cursor_advances_past_arbitrary_refused_ordered_reports(
                extra_refusals in 1usize..=5,
            ) {
                let wf_res = sequence(vec![CapabilityId::const_new::<1>()]);
                prop_assert!(wf_res.is_ok());
                if let Ok(wf) = wf_res {
                    let j1 = JobId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        crate::OrderedWorkerPort::new(PropDurableWorker::default()),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    prop_assert!(
                        coord
                            .start_session(
                                SessionId::const_new::<87>(),
                                wf,
                                Context::empty(),
                                tag
                            )
                            .is_ok()
                    );
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(
                        coord.worker_mut().enqueue_sequenced_report(
                            crate::SequencedWorkerReport {
                                seq: crate::JobReportSeq::INITIAL,
                                report: WorkerReport::Started { job: j1 },
                            }
                        ),
                        Ok(())
                    );
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    for i in 0..extra_refusals {
                        let Some(seq) = crate::JobReportSeq::try_from_u64(i as u64 + 2) else {
                            return Err(TestCaseError::fail("invalid JobReportSeq"));
                        };
                        prop_assert_eq!(
                            coord.worker_mut().enqueue_sequenced_report(
                                crate::SequencedWorkerReport {
                                    seq,
                                    report: WorkerReport::Started { job: j1 },
                                }
                            ),
                            Ok(())
                        );
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::ReportRefused)
                        );
                    }

                    let Ok(mut rec) = Coordinator::try_recover_with_context_sink(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        crate::OrderedWorkerPort::new(PropDurableWorker::default()),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    ) else {
                        prop_assert!(false, "recovery must succeed");
                        return Ok(());
                    };
                    let expected_next =
                        crate::JobReportSeq::try_from_u64(extra_refusals as u64 + 2);
                    prop_assert_eq!(rec.worker().orderer().next_expected_seq(j1), expected_next);
                    if let Some(next_seq) = expected_next {
                        prop_assert_eq!(
                            rec.worker_mut().enqueue_sequenced_report(
                                crate::SequencedWorkerReport {
                                    seq: next_seq,
                                    report: WorkerReport::Succeeded {
                                        job: j1,
                                        outcome: tag,
                                        context_delta: vec![1u16],
                                        expansion: None,
                                    },
                                }
                            ),
                            Ok(())
                        );
                        prop_assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    }
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    mod try_recover_with_durable_contexts {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        use super::*;

        static PROP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

        struct PropScopedDir(PathBuf);

        impl PropScopedDir {
            fn new(label: &str) -> Option<Self> {
                let id = PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "symbiote-coord-prop-durable-{label}-{}-{id}",
                    std::process::id()
                ));
                drop(std::fs::remove_dir_all(&path));
                std::fs::create_dir_all(&path).ok()?;
                Some(Self(path))
            }
        }

        impl Drop for PropScopedDir {
            fn drop(&mut self) {
                drop(std::fs::remove_dir_all(&self.0));
            }
        }

        fn start_prop_durable(
            dir: &PropScopedDir,
            session: SessionId,
            item: u16,
        ) -> Option<(crate::SessionBinding, PropDurableWorker)> {
            let pers = crate::SessionPersistence::open(&dir.0).ok()?;
            let ev_store = pers.open_event_log().ok()?;
            let durable_ctx = pers.open_durable_context_store::<u16>().ok()?;
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let mut coord = Coordinator::with_durable_contexts(
                ev_store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                PropDurableWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                durable_ctx,
            );
            let init = Context::try_new(vec![item]).ok()?;
            drop(coord.start_session(session, wf, init, tag).ok()?);
            let binding = coord.session_binding()?;
            let worker = coord.worker().clone();
            Some((binding, worker))
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn recovers_any_session_and_returns_foreign_worker_on_mismatch(
                id_a_raw in 1u64..=500,
                id_b_raw in 501u64..=1_000,
                item_a in any::<u16>(),
                item_b in any::<u16>(),
            ) {
                if let (Some(id_a), Some(id_b), Some(dir_a), Some(dir_b)) = (
                    SessionId::try_from_u64(id_a_raw),
                    SessionId::try_from_u64(id_b_raw),
                    PropScopedDir::new("a"),
                    PropScopedDir::new("b"),
                ) {
                    let Some((binding_a, worker_a)) =
                        start_prop_durable(&dir_a, id_a, item_a)
                    else {
                        prop_assert!(false, "start_prop_durable a failed");
                        return Ok(());
                    };
                    let Some((binding_b, _worker_b)) =
                        start_prop_durable(&dir_b, id_b, item_b)
                    else {
                        prop_assert!(false, "start_prop_durable b failed");
                        return Ok(());
                    };

                    let Ok(pers_b) = crate::SessionPersistence::open(&dir_b.0) else {
                        prop_assert!(false, "open pers_b failed");
                        return Ok(());
                    };
                    let (Ok(ev_b), Ok(ctx_b)) = (
                        pers_b.open_event_log(),
                        pers_b.open_durable_context_store::<u16>(),
                    ) else {
                        prop_assert!(false, "reopen b failed");
                        return Ok(());
                    };
                    let mismatch = Coordinator::try_recover_with_durable_contexts(
                        ev_b,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        worker_a,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ctx_b,
                    );
                    let Err((returned_worker, err)) = mismatch else {
                        prop_assert!(false, "foreign worker must fail closed");
                        return Ok(());
                    };
                    prop_assert_eq!(
                        err,
                        RuntimeError::WorkerSessionMismatch {
                            expected: Some(binding_b),
                            actual: binding_a,
                        }
                    );
                    prop_assert_eq!(returned_worker.session_binding(), Some(binding_a));

                    let Ok(pers_a) = crate::SessionPersistence::open(&dir_a.0) else {
                        prop_assert!(false, "open pers_a failed");
                        return Ok(());
                    };
                    let (Ok(ev_a), Ok(ctx_a)) = (
                        pers_a.open_event_log(),
                        pers_a.open_durable_context_store::<u16>(),
                    ) else {
                        prop_assert!(false, "reopen a failed");
                        return Ok(());
                    };
                    let recovered = Coordinator::try_recover_with_durable_contexts(
                        ev_a,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        returned_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ctx_a,
                    );
                    prop_assert!(recovered.is_ok());
                    if let Ok(rec) = recovered {
                        prop_assert_eq!(rec.view().session_id(), Some(id_a));
                        prop_assert_eq!(rec.session_binding(), Some(binding_a));
                    }
                }
            }
        }
    }

    mod verify_worker_binding {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn agrees_with_recover_for_any_persisted_run_salt(
                salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                salt_b_raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                prop_assume!(salt_a_raw != salt_b_raw);
                if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                    core::num::NonZeroU64::new(salt_a_raw),
                    core::num::NonZeroU64::new(salt_b_raw),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                ) && let (Ok(salt_a), Ok(salt_b)) = (
                    crate::domain::SessionRunSalt::try_new(nz_a),
                    crate::domain::SessionRunSalt::try_new(nz_b),
                ) {
                    type PropCoord = Coordinator<
                        u16,
                        InMemoryEventLogStore,
                        InMemoryPatternCatalog<CapabilityId, GuardTag>,
                        PropDurableWorker,
                        DeterministicEnv,
                    >;
                    let sid = SessionId::const_new::<1>();
                    let tag = GuardTag::const_new::<1>();
                    let Ok(mut a) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .with_run_salt(salt_a) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert!(a.start_session(sid, wf.clone(), Context::empty(), tag).is_ok());

                    let Ok(mut b) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .with_run_salt(salt_b) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert!(b.start_session(sid, wf, Context::empty(), tag).is_ok());

                    let expected_a = a.session_binding();
                    let expected_b = b.session_binding();
                    let verify_match =
                        PropCoord::verify_worker_binding(a.store(), a.contexts(), a.worker());
                    let rec_match = Coordinator::recover(
                        a.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        a.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        a.contexts().clone(),
                    );
                    let try_rec_match = Coordinator::try_recover_with_context_sink(
                        a.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        a.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        a.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    );
                    prop_assert_eq!(verify_match, Ok(expected_a));
                    prop_assert_eq!(rec_match.ok().and_then(|c| c.session_binding()), expected_a);
                    prop_assert_eq!(
                        try_rec_match.ok().and_then(|c| c.session_binding()),
                        expected_a
                    );

                    let expected_mismatch = expected_a.map(|actual| {
                        RuntimeError::WorkerSessionMismatch { expected: expected_b, actual }
                    });
                    let verify_mismatch =
                        PropCoord::verify_worker_binding(b.store(), b.contexts(), a.worker());
                    let rec_mismatch = Coordinator::recover(
                        b.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        a.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                    );
                    let try_rec_mismatch = Coordinator::try_recover_with_context_sink(
                        b.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        a.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                        crate::event_store::NoopContextSink,
                    );
                    prop_assert_eq!(verify_mismatch.err(), expected_mismatch.clone());
                    prop_assert_eq!(rec_mismatch.err(), expected_mismatch.clone());
                    prop_assert_eq!(
                        try_rec_mismatch.err().map(|(_w, e)| e),
                        expected_mismatch
                    );
                }
            }
        }
    }

    mod try_with_run_salt {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn returns_coordinator_intact_on_post_start_rejection_for_any_salt_pair(
                salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                salt_b_raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                    core::num::NonZeroU64::new(salt_a_raw),
                    core::num::NonZeroU64::new(salt_b_raw),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                ) && let (Ok(salt_a), Ok(salt_b)) = (
                    crate::domain::SessionRunSalt::try_new(nz_a),
                    crate::domain::SessionRunSalt::try_new(nz_b),
                ) {
                    let Ok(mut coord) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .try_with_run_salt(salt_a) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert_eq!(coord.run_salt(), Some(salt_a));
                    prop_assert!(coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok());
                    let binding_before = coord.session_binding();
                    let Err((returned, err)) = coord.try_with_run_salt(salt_b) else {
                        prop_assert!(false, "post-start try_with_run_salt must fail");
                        return Ok(());
                    };
                    prop_assert_eq!(
                        err,
                        RuntimeError::Kernel(
                            symbiote_kernel::KernelError::SessionAlreadyStarted
                        )
                    );
                    prop_assert_eq!(returned.run_salt(), Some(salt_a));
                    prop_assert_eq!(returned.session_binding(), binding_before);
                }
            }
        }
    }

    mod with_run_salt {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn rejects_post_start_salt_change_for_any_salt_pair(
                salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                salt_b_raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                if let (Some(nz_a), Some(nz_b), Ok(wf)) = (
                    core::num::NonZeroU64::new(salt_a_raw),
                    core::num::NonZeroU64::new(salt_b_raw),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                ) && let (Ok(salt_a), Ok(salt_b)) = (
                    crate::domain::SessionRunSalt::try_new(nz_a),
                    crate::domain::SessionRunSalt::try_new(nz_b),
                ) {
                    let Ok(mut coord) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .with_run_salt(salt_a) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert_eq!(coord.run_salt(), Some(salt_a));
                    prop_assert!(coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok());
                    prop_assert_eq!(
                        coord.with_run_salt(salt_b).err(),
                        Some(RuntimeError::Kernel(
                            symbiote_kernel::KernelError::SessionAlreadyStarted,
                        ))
                    );
                }
            }
        }
    }

    mod run_salt {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn round_trips_persisted_salt_through_recovery(
                salt_raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                if let (Some(nz), Ok(wf)) = (
                    core::num::NonZeroU64::new(salt_raw),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                ) && let Ok(salt) = crate::domain::SessionRunSalt::try_new(nz)
                {
                    let Ok(mut coord) = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    )
                    .with_run_salt(salt) else {
                        prop_assert!(false, "fresh coordinator must accept run salt");
                        return Ok(());
                    };
                    prop_assert!(coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok());
                    let recovered = Coordinator::recover(
                        coord.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        coord.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    );
                    prop_assert_eq!(recovered.ok().and_then(|c| c.run_salt()), Some(salt));
                }
            }
        }
    }

    mod resolve_in_doubt_cancelled {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn resolves_any_crashed_cancel_request_with_fresh_worker_and_replay_parity(
                cap_raw in 1u16..=64,
                mark_running in any::<bool>(),
            ) {
                let wf_res = CapabilityId::try_from_u16(cap_raw).and_then(|cap| sequence(vec![cap]).ok());
                prop_assert!(wf_res.is_some());
                if let Some(wf) = wf_res {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut before = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(before
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            tag,
                        )
                        .is_ok());
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    if mark_running {
                        before.worker_mut().reports.clear();
                        before
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::Started { job: j1 });
                        prop_assert_eq!(
                            before.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                    }
                    prop_assert!(before.request_cancel(j1).is_ok());

                    // Crash before CancelAcknowledged and recover with a fresh unowning worker.
                    let Ok(mut after) = Coordinator::recover(
                        before.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        before.contexts().clone(),
                    ) else {
                        prop_assert!(false, "fresh worker recovery must succeed");
                        return Ok(());
                    };
                    prop_assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(
                        after.view().job(j1).map(|r| (r.phase(), r.is_cancel_requested())),
                        Some((JobPhase::InDoubt, true))
                    );
                    let res = after.resolve_in_doubt_cancelled(j1);
                    prop_assert!(res.is_ok());
                    prop_assert_eq!(
                        after.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::Cancelled)
                    );
                    prop_assert_eq!(after.view().admission_count(), 0);
                    prop_assert!(after.view().is_all_scopes_drained());
                    prop_assert_eq!(
                        symbiote_kernel::ExecutionState::replay(after.store().accepted())
                            .map(|st| st.view().event_log().accepted().to_vec()),
                        Ok(after.view().event_log().accepted().to_vec())
                    );
                }
            }
        }
    }

    mod start_session {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn rejects_any_non_empty_store_even_after_unstarted_refusal(
                cap_raw in 1u16..=16,
                session_raw in 1u64..=16,
                rejected_seq in 1u64..=8,
                use_rejected_only in any::<bool>(),
            ) {
                let Some(cap) = CapabilityId::try_from_u16(cap_raw) else {
                    return Err(TestCaseError::fail("invalid CapabilityId"));
                };
                let Some(session_id) = SessionId::try_from_u64(session_raw) else {
                    return Err(TestCaseError::fail("invalid SessionId"));
                };
                let Ok(wf) = sequence(vec![cap]) else {
                    return Err(TestCaseError::fail("invalid sequence workflow"));
                };
                let Ok(rej_id) = EventId::try_new(1, rejected_seq) else {
                    return Err(TestCaseError::fail("invalid rejected EventId"));
                };

                let tag = GuardTag::const_new::<1>();
                let store = if use_rejected_only {
                    let mut s = InMemoryEventLogStore::new();
                    prop_assert_eq!(s.persist_rejected(rej_id, "prior"), Ok(()));
                    s
                } else {
                    let mut seed = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        AutoWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(
                        seed.start_session(session_id, wf.clone(), Context::empty(), tag)
                            .is_ok()
                    );
                    seed.store().clone()
                };

                let mut fresh_env = DeterministicEnv::new();
                fresh_env.set_producer_next_seq(
                    super::super::super::COORDINATOR_PRODUCER,
                    symbiote_event_log::LocalSeq::const_new::<100>(),
                );
                let Ok(expected_cancel_id) = EventId::try_new(1, 100) else {
                    return Err(TestCaseError::fail("invalid cancel EventId"));
                };
                let mut fresh = Coordinator::new(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    AutoWorker::default(),
                    fresh_env,
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                let cancel_refused = matches!(
                    fresh.request_cancel(JobId::const_new::<99>()),
                    Err(RuntimeError::Refused { id, .. }) if id == expected_cancel_id
                );
                prop_assert!(cancel_refused);
                prop_assert_eq!(
                    fresh.start_session(session_id, wf, Context::empty(), tag),
                    Err(RuntimeError::StoreNotEmpty)
                );
            }

            #[test]
            fn dirty_unbound_ordered_worker_fails_preflight_without_persisting_history(
                raw_sid in 1u64..=1_000,
                raw_job in 1u64..=1_000,
                raw_seq in 1u64..=16,
            ) {
                let Some(session_id) = SessionId::try_from_u64(raw_sid) else {
                    return Err(TestCaseError::fail("invalid SessionId"));
                };
                let Some(job) = JobId::try_from_u64(raw_job) else {
                    return Err(TestCaseError::fail("invalid JobId"));
                };
                let Some(seq) = crate::JobReportSeq::try_from_u64(raw_seq) else {
                    return Err(TestCaseError::fail("invalid JobReportSeq"));
                };
                let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                    return Err(TestCaseError::fail("invalid workflow"));
                };
                let Ok(seed) = Context::try_new(vec![1u16]) else {
                    return Err(TestCaseError::fail("invalid context"));
                };
                let tag = GuardTag::const_new::<1>();
                let mut worker = crate::OrderedWorkerPort::new(PropDurableWorker::default());
                worker.restore_job_seq(job, seq);
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                prop_assert_eq!(
                    coord.start_session(session_id, wf, seed, tag),
                    Err(RuntimeError::DirtyUnboundWorker { expected: None })
                );
                prop_assert!(coord.store().is_empty());
                prop_assert_eq!(coord.contexts().len(), 0);
            }
        }
    }

    mod tick {
        use super::*;

        struct PropFallbackStore {
            inner: InMemoryEventLogStore,
            transient_failures_left: u8,
        }

        impl EventLogStore for PropFallbackStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                self.inner.load_snapshot()
            }

            fn persist_accepted(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
            ) -> Result<(), StoreError> {
                self.persist_accepted_with_metadata(
                    event,
                    &crate::AcceptedReportMetadata::default(),
                )
            }

            fn persist_accepted_with_metadata(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
                metadata: &crate::AcceptedReportMetadata,
            ) -> Result<(), StoreError> {
                if matches!(event.payload(), Fact::JobSucceeded { .. }) {
                    return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
                }
                if self.transient_failures_left > 0
                    && matches!(event.payload(), Fact::JobFailed { .. })
                {
                    self.transient_failures_left -= 1;
                    return Err(StoreError::Io {
                        op: crate::StoreIoOp::WriteFile,
                        kind: crate::StoreIoErrorKind::Interrupted,
                    });
                }
                self.inner.persist_accepted_with_metadata(event, metadata)
            }

            fn accepted_report_metadata(
                &self,
                event_id: EventId,
            ) -> Option<crate::AcceptedReportMetadata> {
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

            fn job_report_cursors(
                &self,
            ) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
                self.inner.job_report_cursors()
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn transient_fallback_retries_preserve_uncommitted_worker_event_id(
                cap_raw in 1u16..=16,
                transient_failures in 0u8..=3,
                pin_near_max_seq in any::<bool>(),
            ) {
                let Some(cap) = CapabilityId::try_from_u16(cap_raw) else {
                    return Err(TestCaseError::fail("invalid CapabilityId"));
                };
                let Ok(wf) = sequence(vec![cap]) else {
                    return Err(TestCaseError::fail("invalid sequence workflow"));
                };
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut env = DeterministicEnv::new();
                let expected_fallback_seq = if pin_near_max_seq {
                    env.set_producer_next_seq(
                        super::super::super::WORKER_PRODUCER,
                        symbiote_event_log::LocalSeq::const_new::<
                            9_223_372_036_854_775_806,
                        >(),
                    );
                    9_223_372_036_854_775_807
                } else {
                    2
                };
                let mut coord = Coordinator::new(
                    PropFallbackStore {
                        inner: InMemoryEventLogStore::new(),
                        transient_failures_left: transient_failures,
                    },
                    InMemoryPatternCatalog::new(),
                    AutoWorker::default(),
                    env,
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                prop_assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                for _ in 0..transient_failures {
                    prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                    prop_assert_eq!(
                        coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::Running)
                    );
                }
                let Ok(TickOutcome::Progressed(acc)) = coord.tick() else {
                    return Err(TestCaseError::fail(
                        "expected TickOutcome::Progressed with fallback JobFailed",
                    ));
                };
                prop_assert_eq!(
                    EventId::try_new(2, expected_fallback_seq).ok(),
                    Some(acc.id())
                );
                let is_val_rejected = matches!(
                    acc.payload(),
                    Fact::JobFailed {
                        job,
                        reason: FailureKind::ValidationRejected,
                        ..
                    } if *job == j1
                );
                prop_assert!(is_val_rejected);
                prop_assert_eq!(coord.view().admission_count(), 0);
                prop_assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
            }

            #[test]
            fn retires_any_oversized_worker_report_bytes_without_stranding_pending_report(
                extra_bytes in 1usize..=65_536,
            ) {
                use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

                use crate::coordinator::tests::coordinator::tick::{
                    SizedBytesItem, SizedBytesWorker, build_side_sibling_workflow,
                };

                let wf = build_side_sibling_workflow();
                let seed = Context::try_new(vec![SizedBytesItem {
                    tag: 1,
                    bytes: MAX_CONTEXT_TOTAL_BYTES / 2,
                }])
                .ok();
                prop_assert!(wf.is_some() && seed.is_some());
                if let (Some(wf), Some(seed)) = (wf, seed) {
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        SizedBytesWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        ContextStore::<SizedBytesItem>::new(),
                    );
                    prop_assert!(
                        coord
                            .start_session(SessionId::const_new::<130>(), wf, seed, tag)
                            .is_ok()
                    );
                    let j1 = JobId::const_new::<1>();
                    for _ in 0..2 {
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                    }
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: None,
                    });
                    for _ in 0..6 {
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                    }
                    let side_job = coord
                        .worker()
                        .dispatched
                        .iter()
                        .find(|d| d.input.capability().as_u16() == 2)
                        .map(|d| d.job_id);
                    let main_job = coord
                        .worker()
                        .dispatched
                        .iter()
                        .find(|d| d.input.capability().as_u16() == 3)
                        .map(|d| d.job_id);
                    if let (Some(side_job), Some(main_job)) = (side_job, main_job) {
                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::Started { job: side_job });
                        coord
                            .worker_mut()
                            .reports
                            .push_back(WorkerReport::Started { job: main_job });
                        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                            job: side_job,
                            outcome: tag,
                            context_delta: vec![SizedBytesItem {
                                tag: 2,
                                bytes: (MAX_CONTEXT_TOTAL_BYTES / 2) + extra_bytes,
                            }],
                            expansion: None,
                        });
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                        let retired = coord.tick();
                        let is_validation_rejected = matches!(
                            retired,
                            Ok(TickOutcome::Progressed(ref acc))
                                if matches!(
                                    acc.payload(),
                                    Fact::JobFailed {
                                        job,
                                        reason: FailureKind::ValidationRejected,
                                        ..
                                    } if *job == side_job
                                )
                        );
                        prop_assert!(is_validation_rejected);
                        prop_assert!(coord.pending_reports.is_empty());
                        prop_assert!(coord.request_cancel(main_job).is_ok());
                    }
                }
            }

            #[test]
            fn retires_any_oversized_atomic_fan_in_bytes_before_dispatch(
                extra_bytes in 1usize..=65_536,
            ) {
                use symbiote_context::MAX_CONTEXT_TOTAL_BYTES;

                use crate::coordinator::tests::coordinator::tick::{
                    SizedBytesItem, SizedBytesWorker,
                    build_side_atomic_fan_in_with_main_workflow,
                };

                let wf = build_side_atomic_fan_in_with_main_workflow();
                prop_assert!(wf.is_some());
                if let Some(wf) = wf {
                    let tag = GuardTag::const_new::<1>();
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        SizedBytesWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                        ContextStore::<SizedBytesItem>::new(),
                    );
                    prop_assert!(
                        coord
                            .start_session(
                                SessionId::const_new::<131>(),
                                wf,
                                Context::empty(),
                                tag,
                            )
                            .is_ok()
                    );
                    let mut join_rejected = false;
                    let mut completed = false;
                    for _ in 0..48 {
                        match coord.tick() {
                            Ok(TickOutcome::Progressed(acc)) => match acc.payload() {
                                Fact::JobSubmitted { job, .. } => {
                                    let cap = coord
                                        .view()
                                        .job(*job)
                                        .map_or(0, |r| r.capability.as_u16());
                                    let delta = match cap {
                                        2 => vec![SizedBytesItem {
                                            tag: 2,
                                            bytes: MAX_CONTEXT_TOTAL_BYTES / 2,
                                        }],
                                        3 => vec![SizedBytesItem {
                                            tag: 3,
                                            bytes: (MAX_CONTEXT_TOTAL_BYTES / 2) + extra_bytes,
                                        }],
                                        _ => vec![SizedBytesItem {
                                            tag: u32::from(cap),
                                            bytes: 8,
                                        }],
                                    };
                                    coord
                                        .worker_mut()
                                        .reports
                                        .push_back(WorkerReport::Started { job: *job });
                                    coord.worker_mut().reports.push_back(
                                        WorkerReport::Succeeded {
                                            job: *job,
                                            outcome: tag,
                                            context_delta: delta,
                                            expansion: None,
                                        },
                                    );
                                }
                                Fact::JobFailed {
                                    job,
                                    reason: FailureKind::ValidationRejected,
                                    ..
                                } if coord
                                    .view()
                                    .job(*job)
                                    .is_some_and(|r| r.capability.as_u16() == 4) =>
                                {
                                    join_rejected = true;
                                }
                                _ => {}
                            },
                            Ok(TickOutcome::Completed(_)) => {
                                completed = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(err) => prop_assert!(false, "unexpected tick error: {err:?}"),
                        }
                    }
                    prop_assert!(join_rejected);
                    prop_assert!(completed);
                    prop_assert!(
                        coord
                            .worker()
                            .dispatched
                            .iter()
                            .all(|d| d.input.capability().as_u16() != 4)
                    );
                }
            }

            #[test]
            fn drop_budget_exhaustion_reports_completed_for_any_completed_split_session(
                raw_sid in 1u64..=1_000,
                extra_flood in 0usize..=8,
            ) {
                use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;
                use crate::coordinator::tests::coordinator::tick::make_flood_split_wf;

                let Some(session_id) = SessionId::try_from_u64(raw_sid) else {
                    return Err(TestCaseError::fail("invalid SessionId"));
                };
                let Some(wf) = make_flood_split_wf() else {
                    return Err(TestCaseError::fail("invalid split workflow"));
                };
                let tag = GuardTag::const_new::<1>();
                let j3 = JobId::const_new::<3>();
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    PropDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                prop_assert!(coord.start_session(session_id, wf, Context::empty(), tag).is_ok());
                // j1: create, submit (auto-enqueues Started+Succeeded), Started, Succeeded.
                for _ in 0..4 {
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                // Create j2 & j3, submit j2 (auto-enqueues Started+Succeeded), Started+Succeeded j2, submit j3.
                for _ in 0..6 {
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                // Replace j3's auto-queued Succeeded with Failed(TimedOut) + capped late notifications.
                coord.worker_mut().reports.clear();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                coord.worker_mut().reports.push_back(WorkerReport::Failed {
                    job: j3,
                    reason: FailureKind::TimedOut,
                });
                for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                    coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                        job: j3,
                        detail: format!("cap-{idx}"),
                    });
                }
                for _ in 0..(2 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                prop_assert!(coord.view().is_root_exited());
                prop_assert!(coord.view().is_all_scopes_drained());
                for idx in 0..(MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + extra_flood) {
                    coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                        job: j3,
                        detail: format!("flood-{idx}"),
                    });
                }
                prop_assert_eq!(
                    coord.tick(),
                    Ok(TickOutcome::Completed(coord.view().root_exit_tokens()))
                );
            }

            #[test]
            fn finished_session_multi_tick_flood_never_emits_idle(
                raw_sid in 1u64..=1_000,
                extra_flood in 1usize..=64,
                use_drain_only in any::<bool>(),
            ) {
                use symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB;

                use crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK;
                use crate::coordinator::tests::coordinator::tick::make_flood_split_wf;

                let Some(session_id) = SessionId::try_from_u64(raw_sid) else {
                    return Err(TestCaseError::fail("invalid SessionId"));
                };
                let Some(wf) = make_flood_split_wf() else {
                    return Err(TestCaseError::fail("invalid split workflow"));
                };
                let tag = GuardTag::const_new::<1>();
                let j3 = JobId::const_new::<3>();
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    PropDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                );
                prop_assert!(coord.start_session(session_id, wf, Context::empty(), tag).is_ok());
                for _ in 0..10 {
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                coord.worker_mut().reports.clear();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                coord.worker_mut().reports.push_back(WorkerReport::Failed {
                    job: j3,
                    reason: FailureKind::TimedOut,
                });
                for idx in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                    coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                        job: j3,
                        detail: format!("cap-{idx}"),
                    });
                }
                for _ in 0..(2 + MAX_LATE_NOTIFICATIONS_PER_JOB) {
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                prop_assert!(coord.view().is_root_exited());
                prop_assert!(coord.view().is_all_scopes_drained());

                let expected_tokens = coord.view().root_exit_tokens();
                let flood_count =
                    2 * MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK + extra_flood;
                for idx in 0..flood_count {
                    coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                        job: j3,
                        detail: format!("flood-{idx}"),
                    });
                }
                let mut idle_count = 0usize;
                let mut ticks = 0usize;
                for _ in 0..8 {
                    if coord.worker().reports.is_empty() {
                        break;
                    }
                    let before_len = coord.worker().reports.len();
                    let outcome = if use_drain_only {
                        coord.tick_drain_only()
                    } else {
                        coord.tick()
                    };
                    ticks += 1;
                    let expected_after =
                        before_len.saturating_sub(MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK);
                    prop_assert_eq!(coord.worker().reports.len(), expected_after);
                    if outcome == Ok(TickOutcome::Idle) {
                        idle_count += 1;
                    }
                    prop_assert_eq!(outcome, Ok(TickOutcome::Completed(expected_tokens.clone())));
                }
                prop_assert!(coord.worker().reports.is_empty());
                prop_assert_eq!(idle_count, 0);
                prop_assert_eq!(ticks, 3);
            }

            #[test]
            fn buffered_cancel_ack_after_worker_swap_always_reconciles_to_cancelled(
                raw_sid in 1u64..=1_000,
                cap_raw in 1u16..=64,
            ) {
                if let (Some(sid), Some(cap)) =
                    (SessionId::try_from_u64(raw_sid), CapabilityId::try_from_u16(cap_raw))
                    && let Ok(wf) = sequence(vec![cap])
                {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        TransientFaultStore::default(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(sid, wf, Context::empty(), tag).is_ok());
                    for _ in 0..3 {
                        prop_assert_eq!(
                            coord.tick().map(|o| o.kind()),
                            Ok(TickKind::Progressed)
                        );
                    }
                    let Ok(cancel_acc) = coord.request_cancel(j1) else {
                        prop_assert!(false, "request_cancel must succeed");
                        return Ok(());
                    };
                    coord.worker_mut().reports.clear();
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::CancelAcknowledged {
                            job: j1,
                            cancel_event: cancel_acc.id(),
                        });
                    coord.store_mut().fail_next = true;
                    prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

                    let Some(binding) = coord.session_binding() else {
                        prop_assert!(false, "expected session binding");
                        return Ok(());
                    };
                    let mut empty = PropDurableWorker::default();
                    prop_assert_eq!(empty.bind_session(binding), Ok(()));
                    *coord.worker_mut() = empty;

                    prop_assert_eq!(
                        coord.tick().map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    prop_assert_eq!(
                        coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::CancelObserved)
                    );
                    prop_assert_eq!(
                        coord.tick().map(|o| o.kind()),
                        Ok(TickKind::Progressed)
                    );
                    prop_assert_eq!(
                        coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                        Some(JobPhase::Cancelled)
                    );
                    prop_assert_eq!(coord.view().admission_count(), 0);
                }
            }

            #[test]
            fn multi_swap_retains_distinct_unresolved_reports_across_second_replacement(
                sid in 1u64..1000,
                v1 in any::<u16>(),
            ) {
                if let (Some(session), Ok(wf)) = (
                    SessionId::try_from_u64(sid),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                ) {
                    let tag = GuardTag::const_new::<1>();
                    let j1 = JobId::const_new::<1>();
                    let mut coord = Coordinator::new(
                        TransientFaultStore::default(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(coord.start_session(session, wf, Context::empty(), tag).is_ok());
                    // Tick 1..3: Create j1, Submit j1, Started j1.
                    for _ in 0..3 {
                        prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    coord.worker_mut().reports.clear();
                    let Ok(bogus_ev) = EventId::try_new(9, 1) else {
                        return Err(TestCaseError::fail("valid bogus EventId"));
                    };
                    coord.worker_mut().unacked = Some(WorkerReport::CancelAcknowledged {
                        job: j1,
                        cancel_event: bogus_ev,
                    });
                    coord.store_mut().fail_next_reject = true;
                    prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

                    // Swap 1: replacement worker holds distinct unresolved Succeeded(v1) while reject still fails.
                    let w2 = PropDurableWorker {
                        session: coord.worker().session,
                        unacked: Some(WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec![v1],
                            expansion: None,
                        }),
                        ..PropDurableWorker::default()
                    };
                    *coord.worker_mut() = w2;
                    coord.store_mut().fail_next_reject = true;
                    prop_assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));

                    // Swap 2: empty worker 3; both w1's CancelAcknowledged (refused) and w2's Succeeded(v1) survive.
                    let w3 = PropDurableWorker {
                        session: coord.worker().session,
                        ..PropDurableWorker::default()
                    };
                    *coord.worker_mut() = w3;
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    prop_assert_eq!(coord.view().job(j1).map(symbiote_kernel::JobRecord::phase), Some(JobPhase::Succeeded));
                    prop_assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                }
            }
        }
    }

    mod tick_drain_only {
        use super::*;

        proptest! {
            #[test]
            fn never_submits_created_jobs_and_propagates_store_errors(
                sid in 1u64..1000,
                fail_store in any::<bool>(),
            ) {
                if let (Some(session), Ok(wf)) = (
                    SessionId::try_from_u64(sid),
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]),
                ) {
                    let mut coord = Coordinator::new(
                        TransientFaultStore::default(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(
                        coord
                            .start_session(session, wf, Context::empty(), GuardTag::const_new::<1>())
                            .is_ok()
                    );
                    if fail_store {
                        coord.store_mut().fail_next = true;
                        prop_assert!(matches!(coord.tick_drain_only(), Err(RuntimeError::Store(_))));
                    } else {
                        // Materializes Job 1 as Created, then never submits it.
                        prop_assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Blocked));
                        prop_assert_eq!(coord.view().admission_count(), 0);
                        prop_assert_eq!(coord.view().created_jobs().len(), 1);
                    }
                }
            }
        }
    }

    mod tick_with_mode {
        use super::*;

        proptest! {
            #[test]
            fn submits_only_in_normal_mode(
                sid in 1u64..1000,
                normal in any::<bool>(),
            ) {
                if let (Some(session), Ok(wf)) = (
                    SessionId::try_from_u64(sid),
                    sequence(vec![CapabilityId::const_new::<1>()]),
                ) {
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        PropDurableWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::<u16>::new(),
                    );
                    prop_assert!(
                        coord
                            .start_session(session, wf, Context::empty(), GuardTag::const_new::<1>())
                            .is_ok()
                    );
                    // Materialize Job 1 first.
                    prop_assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                    let mode = if normal { TickMode::Normal } else { TickMode::DrainOnly };
                    let outcome = coord.tick_with_mode(mode);
                    if normal {
                        prop_assert_eq!(outcome.map(|o| o.kind()), Ok(TickKind::Progressed));
                        prop_assert_eq!(coord.view().admission_count(), 1);
                    } else {
                        prop_assert_eq!(outcome.map(|o| o.kind()), Ok(TickKind::Blocked));
                        prop_assert_eq!(coord.view().admission_count(), 0);
                    }
                }
            }
        }
    }
}

mod canonical_digest_encoder {
    use proptest::prelude::*;
    use symbiote_kernel::{FailureKind, RetrySafetyEvidence, RetryWitnessId};

    use super::super::CanonicalDigestEncoder;

    proptest! {
        #[test]
        fn length_prefix_framing_prevents_boundary_collisions(
            left in "[a-z0-9]{1,16}",
            right in "[a-z0-9]{1,16}",
        ) {
            let mut split_enc = CanonicalDigestEncoder::new();
            split_enc.write_context_item(&left);
            split_enc.write_context_item(&right);

            let joined = format!("{left}{right}");
            let mut joined_enc = CanonicalDigestEncoder::new();
            joined_enc.write_context_item(&joined);
            joined_enc.write_context_item("");

            prop_assert_ne!(split_enc.finish_u128(), joined_enc.finish_u128());
        }

        #[test]
        fn distinct_retry_evidence_and_failure_kinds_encode_distinctly(
            witness_raw in 1u64..=9_223_372_036_854_775_807u64,
        ) {
            let Some(witness) = RetryWitnessId::try_from_u64(witness_raw) else {
                return Err(TestCaseError::fail("invalid RetryWitnessId"));
            };
            let mut enc_typed = CanonicalDigestEncoder::new();
            enc_typed.write_retry_safety_evidence(RetrySafetyEvidence::typed_semantics(witness));
            let mut enc_policy = CanonicalDigestEncoder::new();
            enc_policy.write_retry_safety_evidence(RetrySafetyEvidence::explicit_policy(witness));
            prop_assert_ne!(enc_typed.finish_u128(), enc_policy.finish_u128());

            let kinds = [
                FailureKind::CapabilityError,
                FailureKind::ValidationRejected,
                FailureKind::TimedOut,
                FailureKind::Cancelled,
            ];
            let digests: Vec<u128> = kinds
                .iter()
                .map(|kind| {
                    let mut enc = CanonicalDigestEncoder::new();
                    enc.write_failure_kind(*kind);
                    enc.finish_u128()
                })
                .collect();
            for i in 0..digests.len() {
                for j in (i + 1)..digests.len() {
                    prop_assert_ne!(digests[i], digests[j]);
                }
            }
        }
    }
}

mod steering_error {
    use proptest::prelude::*;

    use super::super::SteeringError;

    proptest! {
        #[test]
        fn display_mentions_capacity_bound(max in 1usize..1024) {
            let err = SteeringError::QueueFull { max };
            let rendered = err.to_string();
            prop_assert!(rendered.contains(&max.to_string()));
        }
    }
}

mod coordinator_steering_props {
    use proptest::prelude::*;
    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextStore};
    use symbiote_kernel::{CapabilityId, JobId, SessionId};
    use symbiote_petri::GuardTag;
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::super::{
        Coordinator, CoordinatorSteeringState, MAX_PENDING_STEERING_GUIDANCE, RuntimeError,
        SteeringError, SteeringGuidance,
    };
    use crate::{
        DeterministicEnv, DispatchedJob, InMemoryEventLogStore, ProducerProvenance, WorkerError,
        WorkerPort, WorkerReport,
    };

    #[derive(Default)]
    pub(super) struct PropNoopWorker;

    impl WorkerPort<String> for PropNoopWorker {
        fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            None
        }

        fn producer_provenance(&self, _job: &DispatchedJob<String>) -> ProducerProvenance {
            ProducerProvenance::Synthetic
        }

        impl_prop_stateless_worker_tail!(String);
    }

    proptest! {
        #[test]
        fn steering_queue_preserves_fifo_order_and_caps_at_max(
            count in 0usize..=(MAX_PENDING_STEERING_GUIDANCE + 8),
        ) {
            let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                return Err(TestCaseError::fail("workflow construction failed"));
            };
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                PropNoopWorker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            prop_assert!(
                coord
                    .start_session(
                        SessionId::const_new::<77>(),
                        wf,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            prop_assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
            prop_assert!(coord.pause_admissions().is_ok());
            prop_assert_eq!(coord.steering_state(), CoordinatorSteeringState::Paused);
            for idx in 0..count {
                let Ok(guidance) = SteeringGuidance::try_new(format!("g-{idx}")) else {
                    return Err(TestCaseError::fail("valid guidance rejected"));
                };
                let res = coord.inject_guidance(guidance);
                if idx < MAX_PENDING_STEERING_GUIDANCE {
                    prop_assert!(res.is_ok());
                    prop_assert_eq!(coord.pending_guidance().len(), idx + 1);
                } else {
                    prop_assert_eq!(
                        res,
                        Err(RuntimeError::Steering(SteeringError::QueueFull {
                            max: MAX_PENDING_STEERING_GUIDANCE,
                        }))
                    );
                }
            }
            let expected_len = count.min(MAX_PENDING_STEERING_GUIDANCE);
            prop_assert_eq!(coord.pending_guidance().len(), expected_len);
            let recovered = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                PropNoopWorker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                coord.contexts().clone(),
            );
            prop_assert!(recovered.is_ok());
            if let Ok(mut rec) = recovered {
                prop_assert_eq!(rec.steering_state(), CoordinatorSteeringState::Paused);
                prop_assert_eq!(rec.pending_guidance().len(), expected_len);
                prop_assert!(rec.resume_admissions().is_ok());
                prop_assert_eq!(rec.steering_state(), CoordinatorSteeringState::Running);
            }
        }
    }
}

mod multi_session_coordinator_props {
    use proptest::prelude::*;
    use symbiote_atlas::{InMemoryPatternCatalog, sequence};
    use symbiote_context::{Context, ContextStore};
    use symbiote_kernel::{
        CapabilityId, CoordinatorSteeringState, SessionId, SessionStatus, SteeringGuidance,
    };
    use symbiote_petri::GuardTag;
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::coordinator_steering_props::PropNoopWorker;
    use crate::coordinator::Coordinator;
    use crate::env::DeterministicEnv;
    use crate::event_store::InMemoryEventLogStore;

    proptest! {
        #[test]
        fn per_session_pause_guidance_and_cancel_survive_recovery(
            guidance_count in 0usize..=4,
            cancel_second in any::<bool>(),
        ) {
            let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                return Err(TestCaseError::fail("valid workflow"));
            };
            let tag = GuardTag::const_new::<1>();
            let s1 = SessionId::const_new::<1>();
            let s2 = SessionId::const_new::<2>();
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                PropNoopWorker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            let Ok(c1) = Context::try_new(vec!["s1".to_owned()]) else {
                return Err(TestCaseError::fail("valid c1"));
            };
            let Ok(c2) = Context::try_new(vec!["s2".to_owned()]) else {
                return Err(TestCaseError::fail("valid c2"));
            };
            prop_assert!(coord.start_session(s1, wf.clone(), c1, tag).is_ok());
            prop_assert!(coord.start_session(s2, wf, c2, tag).is_ok());
            prop_assert!(coord.pause_session_admissions(s1).is_ok());
            for idx in 0..guidance_count {
                let Ok(g) = SteeringGuidance::try_new(format!("ms-g-{idx}")) else {
                    return Err(TestCaseError::fail("valid guidance"));
                };
                prop_assert!(coord.inject_session_guidance(s1, g).is_ok());
            }
            if cancel_second {
                prop_assert!(coord.cancel_session(s2).is_ok());
            }
            let recovered = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                PropNoopWorker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
            );
            prop_assert!(recovered.is_ok());
            if let Ok(rec) = recovered {
                prop_assert_eq!(rec.session_steering_state(s1), Some(CoordinatorSteeringState::Paused));
                prop_assert_eq!(rec.session_steering_state(s2), Some(CoordinatorSteeringState::Running));
                prop_assert_eq!(rec.session_pending_guidance(s1).len(), guidance_count);
                prop_assert_eq!(rec.session_pending_guidance(s2).len(), 0);
                prop_assert_eq!(
                    rec.view().session(s2).map(|r| r.status),
                    Some(if cancel_second { SessionStatus::Cancelled } else { SessionStatus::Active })
                );
            }
        }
    }
}

mod coordinator_surface_and_helper_contracts {
    use proptest::prelude::*;
    use symbiote_atlas::{InMemoryPatternCatalog, PatternId, PatternVersion, sequence};
    use symbiote_context::{Context, ContextError, ContextId, ContextStore, MAX_CONTEXT_ITEMS};
    use symbiote_event_log::{EventCapacity, EventId, Refusal};
    use symbiote_kernel::{
        CapabilityId, Command, CoordinatorSteeringState, EpochMillis, Fact, FailureKind, JobId,
        KernelError, MAX_PENDING_STEERING_GUIDANCE, RetrySafetyEvidence, RetryWitnessId,
        RevisionId, SessionId, SteeringGuidance,
    };
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, PortKind, Transition, TransitionBody, TransitionId,
        WorkflowNet,
    };
    use symbiote_scheduler::{
        AdmissionCount, BlockedCounts, Capacity, CausalFifoRanker, CreatedJobCount, SchedulerPolicy,
    };

    use super::super::Coordinator;
    use super::super::digest::{
        CanonicalDigestEncoder, check_worker_binding_compatible, collect_fact_context_ids,
        compute_worker_report_digest, verify_or_bind_worker,
        verify_recovered_contexts_against_sink,
    };
    use super::super::errors::{
        MAX_LATE_NOTIFICATION_DETAIL_BYTES, ReportDropCause, ReportRefusalReason, RuntimeError,
        SteeringError, TickOutcome,
    };
    use super::super::ownership_witness::UnownedJobWitness;
    use super::super::persisted::{
        PersistErrorOrigin, PersistedState, map_restore_rejected_error,
        refusal_persist_error_origin,
    };
    use super::super::report_translate::{normalize_worker_report, translate_worker_report};
    use crate::artifact_store::{ArtifactStore, ArtifactStoreError, InMemoryArtifactStore};
    use crate::domain::{
        InvalidRecordReason, JobReportCursor, JobReportSeq, ReportRefusalKind, SessionBinding,
        SessionOriginDigest, SessionRunSalt, StoreCapacityResource, StoreIoErrorKind, StoreIoOp,
        TickKind, WorkerJobOwnership, WorkerRetentionState, WorkerSessionError,
    };
    use crate::env::{DeterministicEnv, EnvError};
    use crate::event_store::{
        AcceptedReportMetadata, ContextStoreSink, EventLogSnapshot, EventLogStore,
        InMemoryEventLogStore, StoreError,
    };
    use crate::refusal_limit::RefusalLimit;
    use crate::soft_limit::{BoundedResourceKind, SoftLimitCrossing, SoftLimitObserver};
    use crate::worker::{
        CancelSignal, DispatchedJob, ExpansionProposal, SequencedWorkerReport, WorkerError,
        WorkerPort, WorkerReport,
    };

    #[derive(Default)]
    struct RecordingSoftObserver {
        crossings: Vec<BoundedResourceKind>,
    }

    impl SoftLimitObserver for RecordingSoftObserver {
        fn observe_soft_limit(&mut self, crossing: SoftLimitCrossing) {
            self.crossings.push(crossing.resource());
        }
    }

    #[derive(Default)]
    struct ConfigurableContextSink {
        fail_persist: Option<StoreError>,
        fail_ensure: Option<StoreError>,
    }

    impl ContextStoreSink<u16> for ConfigurableContextSink {
        fn persist_context(
            &mut self,
            _id: ContextId,
            _context: &Context<u16>,
        ) -> Result<(), StoreError> {
            if let Some(err) = self.fail_persist { Err(err) } else { Ok(()) }
        }

        fn ensure_persisted(
            &mut self,
            _id: ContextId,
            _context: &Context<u16>,
        ) -> Result<(), StoreError> {
            if let Some(err) = self.fail_ensure { Err(err) } else { Ok(()) }
        }
    }

    #[derive(Default)]
    #[expect(
        clippy::struct_excessive_bools,
        reason = "test fault-injection double toggles independent error flags"
    )]
    struct ScriptedStore {
        inner: InMemoryEventLogStore,
        fail_load: bool,
        fail_cursor: bool,
        fail_reject_refusals_full: bool,
        fail_accept_record_too_large: bool,
        pre_snapshot: Option<EventLogSnapshot>,
    }

    impl EventLogStore for ScriptedStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            if self.fail_load {
                return Err(StoreError::Io {
                    op: StoreIoOp::ReadFile,
                    kind: StoreIoErrorKind::Interrupted,
                });
            }
            if let Some(snap) = &self.pre_snapshot {
                return Ok(snap.clone());
            }
            self.inner.load_snapshot()
        }

        fn persist_accepted(
            &mut self,
            event: &symbiote_event_log::Accepted<Fact>,
        ) -> Result<(), StoreError> {
            if self.fail_accept_record_too_large {
                return Err(StoreError::RecordTooLarge { actual: 999_999, limit: 1024 });
            }
            self.inner.persist_accepted(event)
        }

        fn persist_accepted_with_metadata(
            &mut self,
            event: &symbiote_event_log::Accepted<Fact>,
            metadata: &AcceptedReportMetadata,
        ) -> Result<(), StoreError> {
            if self.fail_accept_record_too_large {
                return Err(StoreError::RecordTooLarge { actual: 999_999, limit: 1024 });
            }
            self.inner.persist_accepted_with_metadata(event, metadata)
        }

        fn accepted_report_metadata(&self, event_id: EventId) -> Option<AcceptedReportMetadata> {
            self.inner.accepted_report_metadata(event_id)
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
            if self.fail_reject_refusals_full {
                return Err(StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::RejectedEvents,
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
            if self.fail_cursor {
                return Err(StoreError::Io {
                    op: StoreIoOp::WriteFile,
                    kind: StoreIoErrorKind::Interrupted,
                });
            }
            self.inner.persist_job_report_cursor(job, cursor)
        }

        fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, JobReportCursor> {
            self.inner.job_report_cursors()
        }
    }

    #[derive(Default)]
    struct BindingTestWorker {
        binding: Option<SessionBinding>,
        init_ctx: Option<Context<u16>>,
        retained: bool,
        verify_err: Option<WorkerSessionError>,
        bind_err: Option<WorkerSessionError>,
        post_bind_binding: Option<SessionBinding>,
        post_bind_ctx: Option<Context<u16>>,
        unacked: Option<WorkerReport<u16>>,
        unacked_seq: Option<JobReportSeq>,
        owned_job: Option<JobId>,
        reject_dispatch: bool,
        reports: std::collections::VecDeque<WorkerReport<u16>>,
        now_ms: Option<EpochMillis>,
        skip_bind_store: bool,
    }

    impl WorkerPort<u16> for BindingTestWorker {
        fn dispatch(&mut self, _job: DispatchedJob<u16>) -> Result<(), WorkerError> {
            if self.reject_dispatch {
                Err(WorkerError::DispatchRejected("rejected".to_owned()))
            } else {
                Ok(())
            }
        }
        fn send_cancel(&mut self, _job: JobId, _signal: CancelSignal) {}
        fn poll_report(&mut self) -> Option<WorkerReport<u16>> {
            self.reports.pop_front()
        }
        fn poll_durable_report(&mut self) -> Option<WorkerReport<u16>> {
            if self.unacked.is_none() {
                self.unacked = self.reports.pop_front();
            }
            self.unacked.clone()
        }
        fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<u16>> {
            None
        }
        fn acknowledge_report(&mut self, job: JobId) {
            if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                self.unacked = None;
            }
        }
        fn unacknowledged_report(&self) -> Option<WorkerReport<u16>> {
            self.unacked.clone()
        }
        fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
            self.unacked_seq
        }
        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.owned_job == Some(job) {
                WorkerJobOwnership::Owned
            } else {
                WorkerJobOwnership::Unknown
            }
        }
        fn next_job_deadline(&self, _t: crate::JobDeadlineTarget) -> Option<EpochMillis> {
            None
        }
        fn current_epoch_millis(&self) -> Option<EpochMillis> {
            self.now_ms
        }
        fn session_binding(&self) -> Option<SessionBinding> {
            self.binding
        }
        fn retention_state(&self) -> WorkerRetentionState {
            if self.retained {
                WorkerRetentionState::RetainingWork
            } else {
                WorkerRetentionState::Clean
            }
        }
        fn verify_session_binding(
            &self,
            expected: SessionBinding,
        ) -> Result<(), WorkerSessionError> {
            if let Some(err) = self.verify_err {
                return Err(err);
            }
            crate::verify_worker_session_binding(self.binding, self.retention_state(), expected)
        }
        fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
            if let Some(err) = self.bind_err {
                return Err(err);
            }
            self.binding = Some(self.post_bind_binding.unwrap_or(binding));
            Ok(())
        }
        fn session_initial_context(&self) -> Option<&Context<u16>> {
            self.init_ctx.as_ref()
        }
        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<u16>,
        ) -> Result<(), WorkerSessionError> {
            if let Some(err) = self.verify_err {
                return Err(err);
            }
            crate::verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.binding,
                self.init_ctx.as_ref().is_none_or(|c| c == initial_context),
                expected,
            )
        }
        fn bind_session_with_context(
            &mut self,
            binding: SessionBinding,
            initial_context: &Context<u16>,
        ) -> Result<(), WorkerSessionError> {
            if let Some(err) = self.bind_err {
                return Err(err);
            }
            if !self.skip_bind_store {
                self.binding = Some(self.post_bind_binding.unwrap_or(binding));
                self.init_ctx =
                    Some(self.post_bind_ctx.clone().unwrap_or_else(|| initial_context.clone()));
            }
            Ok(())
        }
        fn producer_provenance(&self, _job: &DispatchedJob<u16>) -> crate::ProducerProvenance {
            crate::ProducerProvenance::Synthetic
        }
        fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}
        fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
    }

    fn build_composite_and_control_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p_in = PlaceId::const_new::<1>();
        let p_mid = PlaceId::const_new::<2>();
        let p_ctrl = PlaceId::const_new::<3>();
        let p_out = PlaceId::const_new::<4>();
        let p_term = PlaceId::const_new::<5>();
        let inner = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        let t_split = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::new(p_in, PortKind::Dependency, Some(GuardTag::const_new::<1>()))],
            vec![p_mid, p_ctrl],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t_comp = Transition::try_new(
            TransitionId::const_new::<2>(),
            vec![
                InputPort::new(p_mid, PortKind::Dependency, Some(GuardTag::const_new::<1>())),
                InputPort::new(p_ctrl, PortKind::Control, None),
            ],
            vec![p_out],
            TransitionBody::Composite(Box::new(inner)),
        )
        .ok()?;
        let t_term = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::new(p_in, PortKind::Dependency, Some(GuardTag::const_new::<2>()))],
            vec![p_term],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let net = PetriNet::try_new(
            vec![p_in, p_mid, p_ctrl, p_out, p_term],
            vec![t_split, t_comp, t_term],
        )
        .ok()?;
        WorkflowNet::try_new(net, p_in, p_out, vec![p_term]).ok()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn errors_refusal_reasons_drop_causes_and_tick_kinds_cover_all_variants(
            raw_job in 1u64..=100,
            raw_seq in 1u64..=100,
            raw_digest in any::<u128>(),
        ) {
            let Some(job) = JobId::try_from_u64(raw_job) else {
                return Err(TestCaseError::fail("valid job id"));
            };
            let Some(seq) = JobReportSeq::try_from_u64(raw_seq) else {
                return Err(TestCaseError::fail("valid seq"));
            };
            let Ok(ev_id) = EventId::try_new(1, raw_seq) else {
                return Err(TestCaseError::fail("valid event id"));
            };
            let Ok(ev_id2) = EventId::try_new(1, raw_seq + 1) else {
                return Err(TestCaseError::fail("valid event id 2"));
            };
            let binding1 = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_u128(raw_digest),
            );
            let binding2 = SessionBinding::new(
                SessionId::const_new::<2>(),
                SessionOriginDigest::from_u128(raw_digest.wrapping_add(1)),
            );

            // ReportRefusalReason round-trip, kind(), Display, and CapacityExceeded exclusion.
            let refusals: Vec<(Refusal<KernelError>, ReportRefusalKind)> = vec![
                (Refusal::RepeatedAcceptedId(ev_id), ReportRefusalKind::RepeatedAcceptedId),
                (Refusal::RepeatedRejectedId(ev_id), ReportRefusalKind::RepeatedRejectedId),
                (Refusal::MissingCause(ev_id), ReportRefusalKind::MissingCause),
                (
                    Refusal::NonMonotonicProducerCause { proposed: ev_id2, cause: ev_id },
                    ReportRefusalKind::NonMonotonicProducerCause,
                ),
                (
                    Refusal::DomainRejected(KernelError::UnknownJob(job)),
                    ReportRefusalKind::DomainRejected,
                ),
            ];
            for (refusal, expected_kind) in refusals {
                let Some(reason) = ReportRefusalReason::try_from_refusal(refusal.clone()) else {
                    return Err(TestCaseError::fail("expected Some reason"));
                };
                prop_assert_eq!(reason.kind(), expected_kind);
                prop_assert!(!reason.to_string().is_empty());
                prop_assert_eq!(reason.into_refusal(), refusal);
            }
            prop_assert_eq!(
                ReportRefusalReason::try_from_refusal(Refusal::CapacityExceeded),
                None
            );

            // ReportDropCause Display for all 4 combinations.
            let dom_reason = ReportRefusalReason::DomainRejected(KernelError::UnknownJob(job));
            for cause in [
                ReportDropCause::NumberUsed { seq, other_recorded: true },
                ReportDropCause::NumberUsed { seq, other_recorded: false },
                ReportDropCause::RefusalNotStored { limit: RefusalLimit::Job, reason: dom_reason.clone() },
                ReportDropCause::RefusalNotStored { limit: RefusalLimit::Log, reason: dom_reason.clone() },
            ] {
                prop_assert!(!cause.to_string().is_empty());
            }

            // RuntimeError Display for all variants including Option-formatted helpers.
            let errors = [
                RuntimeError::Store(StoreError::LockHeld),
                RuntimeError::Artifact(ArtifactStoreError::InvalidDigest(
                    crate::ArtifactDigestError::InvalidHex,
                )),
                RuntimeError::Worker(WorkerError::DispatchRejected("no".to_owned())),
                RuntimeError::Env(EnvError::JobIdExhausted),
                RuntimeError::Kernel(KernelError::UnknownJob(job)),
                RuntimeError::Refused { id: ev_id, refusal: Refusal::MissingCause(ev_id2) },
                RuntimeError::Context(ContextError::LimitExceeded),
                RuntimeError::SnapshotConflict(ev_id),
                RuntimeError::IncompleteContextRecovery(ContextId::const_new::<1>()),
                RuntimeError::EventLogCapacityExceeded,
                RuntimeError::PendingDispatchFailure(job),
                RuntimeError::PendingWorkerReport(job),
                RuntimeError::WorkerStillOwnsJob(job),
                RuntimeError::WorkerSessionMismatch { expected: Some(binding1), actual: binding2 },
                RuntimeError::WorkerSessionMismatch { expected: None, actual: binding2 },
                RuntimeError::DirtyUnboundWorker { expected: Some(binding1) },
                RuntimeError::DirtyUnboundWorker { expected: None },
                RuntimeError::StoreNotEmpty,
                RuntimeError::CancelTerminalOverdue(job),
                RuntimeError::Steering(SteeringError::QueueFull { max: MAX_PENDING_STEERING_GUIDANCE }),
            ];
            for err in errors {
                prop_assert!(!err.to_string().is_empty());
            }

            // TickOutcome::kind covers all 7 variants bijectively.
            let mut log = symbiote_event_log::EventLog::<Fact>::new();
            if let Ok(acc) = log.admit(
                symbiote_event_log::Proposal::<Fact, ()>::new(
                    ev_id,
                    Fact::JobRunning { job, causes: Vec::new() },
                ),
                |_, _| Ok::<(), ()>(()),
            ) {
                prop_assert_eq!(TickOutcome::Progressed(acc).kind(), TickKind::Progressed);
            }
            prop_assert_eq!(
                TickOutcome::ReportRefused { id: ev_id, reason: dom_reason.clone() }.kind(),
                TickKind::ReportRefused
            );
            prop_assert_eq!(
                TickOutcome::ReportDropped {
                    job,
                    cause: ReportDropCause::NumberUsed { seq, other_recorded: true },
                }
                .kind(),
                TickKind::ReportDropped
            );
            prop_assert_eq!(TickOutcome::Completed(Vec::new()).kind(), TickKind::Completed);
            if let Ok(bc) = BlockedCounts::try_new(
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<0>(),
            ) {
                prop_assert_eq!(TickOutcome::Blocked(bc).kind(), TickKind::Blocked);
            }
            prop_assert_eq!(TickOutcome::Stuck(Vec::new()).kind(), TickKind::Stuck);
            prop_assert_eq!(TickOutcome::Idle.kind(), TickKind::Idle);
        }

        #[test]
        fn canonical_digest_worker_binding_context_collection_and_report_translation_invariants(
            raw_job in 1u64..=100,
            raw_digest in any::<u128>(),
        ) {
            let Some(job) = JobId::try_from_u64(raw_job) else {
                return Err(TestCaseError::fail("valid job"));
            };
            let Ok(ev_id) = EventId::try_new(1, 1) else {
                return Err(TestCaseError::fail("valid ev"));
            };
            let enc_default = CanonicalDigestEncoder::default();
            prop_assert_eq!(enc_default, CanonicalDigestEncoder::new());

            // All WorkerReport variants + all FailureKind + both RetrySafetyKind + all ExpansionProposal forms.
            let comp_wf = build_composite_and_control_workflow();
            let pat_id = PatternId::try_new("pat/a".to_owned()).ok();
            let mut reports: Vec<WorkerReport<u16>> = vec![
                WorkerReport::Started { job },
                WorkerReport::InDoubt { job },
                WorkerReport::Reconciled { job },
                WorkerReport::RetryEvidence {
                    job,
                    evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                },
                WorkerReport::RetryEvidence {
                    job,
                    evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<2>()),
                },
                WorkerReport::CancelAcknowledged { job, cancel_event: ev_id },
                WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![1, 2],
                    expansion: None,
                },
                WorkerReport::Failed { job, reason: FailureKind::CapabilityError },
                WorkerReport::Failed { job, reason: FailureKind::ValidationRejected },
                WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                WorkerReport::Failed { job, reason: FailureKind::Cancelled },
                WorkerReport::LateNotification { job, detail: "late".to_owned() },
            ];
            if let Some(wf) = comp_wf {
                reports.push(WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::Inline(wf)),
                });
            }
            if let Some(pid) = pat_id {
                reports.push(WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::PatternRef { id: pid.clone(), version: None }),
                });
                reports.push(WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: pid,
                        version: Some(PatternVersion::const_new::<1>()),
                    }),
                });
            }
            for rep in &reports {
                let d1 = compute_worker_report_digest(rep);
                let d2 = compute_worker_report_digest(rep);
                prop_assert_eq!(d1, d2);
            }

            // normalize_worker_report truncates oversized LateNotification cleanly on UTF-8 boundary.
            let oversized = "é".repeat(MAX_LATE_NOTIFICATION_DETAIL_BYTES);
            let normalized = normalize_worker_report(WorkerReport::<u16>::LateNotification {
                job,
                detail: oversized,
            });
            if let WorkerReport::LateNotification { detail, .. } = normalized {
                prop_assert!(detail.len() <= MAX_LATE_NOTIFICATION_DETAIL_BYTES);
            } else {
                return Err(TestCaseError::fail("expected LateNotification"));
            }

            // Worker binding compatibility and post-bind verification guards.
            let b1 = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_u128(raw_digest),
            );
            let b2 = SessionBinding::new(
                SessionId::const_new::<2>(),
                SessionOriginDigest::from_u128(raw_digest.wrapping_add(1)),
            );
            let ctx1 = Context::<u16>::empty();
            let Ok(ctx2) = Context::try_new(vec![9u16]) else {
                return Err(TestCaseError::fail("valid ctx2"));
            };
            let w_bound = BindingTestWorker { binding: Some(b1), ..BindingTestWorker::default() };
            prop_assert_eq!(
                check_worker_binding_compatible(&w_bound, None),
                Err(RuntimeError::WorkerSessionMismatch { expected: None, actual: b1 })
            );
            let w_dirty_ret = BindingTestWorker { retained: true, ..BindingTestWorker::default() };
            prop_assert_eq!(
                check_worker_binding_compatible(&w_dirty_ret, None),
                Err(RuntimeError::DirtyUnboundWorker { expected: None })
            );
            let mut w_compat_err = BindingTestWorker {
                verify_err: Some(WorkerSessionError::DirtyUnbound),
                ..BindingTestWorker::default()
            };
            prop_assert_eq!(
                verify_or_bind_worker(&mut w_compat_err, Some((b1, &ctx1))),
                Err(RuntimeError::DirtyUnboundWorker { expected: Some(b1) })
            );
            // Post-bind checks when worker returns None for session_binding() / session_initial_context().
            {
                struct NonTrackingWorker;
                impl WorkerPort<u16> for NonTrackingWorker {
                    fn dispatch(&mut self, _: DispatchedJob<u16>) -> Result<(), WorkerError> { Ok(()) }
                    fn send_cancel(&mut self, _: JobId, _: CancelSignal) {}
                    fn poll_report(&mut self) -> Option<WorkerReport<u16>> { None }
                    fn producer_provenance(&self, _: &DispatchedJob<u16>) -> crate::ProducerProvenance {
                        crate::ProducerProvenance::Synthetic
                    }
                    impl_prop_stateless_worker_tail!(u16);
                }
                prop_assert_eq!(verify_or_bind_worker(&mut NonTrackingWorker, Some((b1, &ctx1))), Ok(()));
            }
            // Same BindingTestWorker monomorphization returning None after bind_session_with_context (digest.rs:348, 356).
            let mut w_skip_store = BindingTestWorker { skip_bind_store: true, ..BindingTestWorker::default() };
            prop_assert_eq!(verify_or_bind_worker(&mut w_skip_store, Some((b1, &ctx1))), Ok(()));
            // derive_session_identity_from_events edge cases: empty slice, non-SessionStarted event, missing context.
            let empty_cs = ContextStore::<u16>::new();
            prop_assert_eq!(
                super::super::digest::derive_session_identity_from_events::<u16>(&[], &empty_cs),
                None
            );
            let mut non_start_log = symbiote_event_log::EventLog::<Fact>::new();
            if let Ok(non_s) = non_start_log.admit(
                symbiote_event_log::Proposal::<Fact, ()>::new(ev_id, Fact::JobRunning { job, causes: Vec::new() }),
                |_, _| Ok::<(), ()>(()),
            ) {
                prop_assert_eq!(
                    super::super::digest::derive_session_identity_from_events::<u16>(
                        core::slice::from_ref(&non_s),
                        &empty_cs,
                    ),
                    None
                );
            }
            let w_dirty_ctx = BindingTestWorker { init_ctx: Some(ctx1.clone()), ..BindingTestWorker::default() };
            prop_assert_eq!(
                check_worker_binding_compatible(&w_dirty_ctx, None),
                Err(RuntimeError::DirtyUnboundWorker { expected: None })
            );
            let w_verify_dirty = BindingTestWorker {
                verify_err: Some(WorkerSessionError::DirtyUnbound),
                ..BindingTestWorker::default()
            };
            prop_assert_eq!(
                check_worker_binding_compatible(&w_verify_dirty, Some((b1, &ctx1))),
                Err(RuntimeError::DirtyUnboundWorker { expected: Some(b1) })
            );
            let mut w_bind_already = BindingTestWorker {
                bind_err: Some(WorkerSessionError::AlreadyBound(b2)),
                ..BindingTestWorker::default()
            };
            prop_assert_eq!(
                verify_or_bind_worker(&mut w_bind_already, Some((b1, &ctx1))),
                Err(RuntimeError::WorkerSessionMismatch { expected: Some(b1), actual: b2 })
            );
            let mut w_bind_dirty = BindingTestWorker {
                bind_err: Some(WorkerSessionError::DirtyUnbound),
                ..BindingTestWorker::default()
            };
            prop_assert_eq!(
                verify_or_bind_worker(&mut w_bind_dirty, Some((b1, &ctx1))),
                Err(RuntimeError::DirtyUnboundWorker { expected: Some(b1) })
            );
            let mut w_wrong_post_binding = BindingTestWorker {
                post_bind_binding: Some(b2),
                ..BindingTestWorker::default()
            };
            prop_assert_eq!(
                verify_or_bind_worker(&mut w_wrong_post_binding, Some((b1, &ctx1))),
                Err(RuntimeError::WorkerSessionMismatch { expected: Some(b1), actual: b2 })
            );
            let mut w_wrong_post_ctx = BindingTestWorker {
                post_bind_ctx: Some(ctx2),
                ..BindingTestWorker::default()
            };
            prop_assert_eq!(
                verify_or_bind_worker(&mut w_wrong_post_ctx, Some((b1, &ctx1))),
                Err(RuntimeError::WorkerSessionMismatch { expected: Some(b1), actual: b1 })
            );

            // collect_fact_context_ids covers every context-bearing Fact variant.
            let cid = ContextId::const_new::<1>();
            let tok = symbiote_kernel::KernelToken::new(ev_id, cid, GuardTag::const_new::<1>());
            let mut ids = Vec::new();
            collect_fact_context_ids(
                &Fact::SessionCompleted {
                    session: SessionId::const_new::<1>(),
                    head_context_id: cid,
                    causes: Vec::new(),
                },
                &mut ids,
            );
            collect_fact_context_ids(
                &Fact::ContextUpdated {
                    session: SessionId::const_new::<1>(),
                    previous_head: cid,
                    context_id: cid,
                    causes: Vec::new(),
                },
                &mut ids,
            );
            collect_fact_context_ids(
                &Fact::CompositeEntryRejected {
                    parent_scope: symbiote_kernel::ROOT_SCOPE_ID,
                    parent_revision: RevisionId::const_new::<1>(),
                    transition: TransitionId::const_new::<1>(),
                    consumed_tokens: vec![tok],
                    reason: symbiote_kernel::CompositeEntryRejectionReason::ContextLimitExceeded,
                    causes: Vec::new(),
                },
                &mut ids,
            );
            collect_fact_context_ids(
                &Fact::CompositeEntered {
                    parent_scope: symbiote_kernel::ROOT_SCOPE_ID,
                    parent_revision: RevisionId::const_new::<1>(),
                    child_scope: symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                    transition: TransitionId::const_new::<1>(),
                    consumed_tokens: vec![tok],
                    entry_context_id: cid,
                    entry_outcome: GuardTag::const_new::<1>(),
                    causes: Vec::new(),
                },
                &mut ids,
            );
            collect_fact_context_ids(
                &Fact::CompositeExited {
                    parent_scope: symbiote_kernel::ROOT_SCOPE_ID,
                    child_scope: symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                    exit_token: tok,
                    causes: Vec::new(),
                },
                &mut ids,
            );
            prop_assert_eq!(ids.len(), 6);

            // verify_recovered_contexts_against_sink detects missing contexts & sink errors.
            let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                return Err(TestCaseError::fail("valid wf"));
            };
            let mut contexts = ContextStore::<u16>::new();
            let Ok(init_id) = contexts.intern(Context::empty()) else {
                return Err(TestCaseError::fail("intern"));
            };
            let mut persisted = PersistedState::with_max_events(
                ScriptedStore::default(),
                EventCapacity::const_new::<16>(),
            );
            drop(persisted.apply_and_persist(
                symbiote_event_log::Proposal::<Command, ()>::new(
                    ev_id,
                    Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: init_id,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ),
                &contexts,
            ));
            let empty_contexts = ContextStore::<u16>::new();
            prop_assert_eq!(
                super::super::digest::derive_session_identity_from_events(
                    persisted.view().event_log().accepted(),
                    &empty_contexts,
                ),
                None
            );
            let mut ok_sink = ConfigurableContextSink::default();
            prop_assert_eq!(
                verify_recovered_contexts_against_sink(persisted.view(), &empty_contexts, &mut ok_sink),
                Err(RuntimeError::IncompleteContextRecovery(init_id))
            );
            let mut fail_ensure_sink = ConfigurableContextSink {
                fail_ensure: Some(StoreError::LockHeld),
                ..ConfigurableContextSink::default()
            };
            prop_assert_eq!(
                verify_recovered_contexts_against_sink(persisted.view(), &contexts, &mut fail_ensure_sink),
                Err(RuntimeError::Store(StoreError::LockHeld))
            );

            // PersistedState helper invariants: refusal_persist_error_origin, map_restore_rejected_error,
            // ensure_empty_store_for_fresh_start, replay_store, and settle_without_event.
            let dom_ref = Refusal::DomainRejected(KernelError::UnknownJob(job));
            prop_assert_eq!(
                refusal_persist_error_origin(
                    &StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::RejectedEvents,
                        limit: 1,
                    },
                    &dom_ref,
                ),
                PersistErrorOrigin::RefusalWithoutRoom(ReportRefusalReason::DomainRejected(
                    KernelError::UnknownJob(job)
                ))
            );
            prop_assert_eq!(
                refusal_persist_error_origin(
                    &StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::RejectedEvents,
                        limit: 1,
                    },
                    &Refusal::CapacityExceeded,
                ),
                PersistErrorOrigin::Other
            );
            prop_assert_eq!(
                refusal_persist_error_origin(&StoreError::LockHeld, &dom_ref),
                PersistErrorOrigin::Other
            );
            prop_assert_eq!(
                map_restore_rejected_error(KernelError::EventLogCapacityExceeded),
                RuntimeError::EventLogCapacityExceeded
            );
            prop_assert_eq!(
                map_restore_rejected_error(KernelError::EventIdConflict(ev_id)),
                RuntimeError::SnapshotConflict(ev_id)
            );
            prop_assert_eq!(
                map_restore_rejected_error(KernelError::UnknownJob(job)),
                RuntimeError::Kernel(KernelError::UnknownJob(job))
            );
            // UnownedJobWitness::into_cancelled_in_doubt rejects unknown and non-in-doubt jobs.
            let Ok(witness_unknown) = UnownedJobWitness::probe(job, WorkerJobOwnership::Unknown) else {
                return Err(TestCaseError::fail("unowned witness"));
            };
            prop_assert_eq!(
                witness_unknown.into_cancelled_in_doubt(persisted.view()).err(),
                Some(RuntimeError::Kernel(KernelError::UnknownJob(job)))
            );
            // replay_store with missing context & non-missing kernel error.
            let missing_ctx_res = PersistedState::replay_store(persisted.store(), &empty_contexts);
            prop_assert_eq!(
                missing_ctx_res.err(),
                Some(RuntimeError::IncompleteContextRecovery(init_id))
            );
            // settle_without_event cursor skip vs persist vs error.
            let rep = WorkerReport::<u16>::Started { job };
            let s1 = JobReportSeq::const_new::<1>();
            prop_assert!(persisted.settle_without_event(&rep, Some(s1)).is_ok());
            // Already covered cursor is a no-op even if persist_job_report_cursor would fail.
            persisted.store_mut().fail_cursor = true;
            prop_assert!(persisted.settle_without_event(&rep, Some(s1)).is_ok());
            // Advancing cursor past stored surfaces StoreError.
            prop_assert!(
                persisted
                    .settle_without_event(&rep, Some(JobReportSeq::const_new::<2>()))
                    .is_err()
            );
            // Preexisting rejected snapshot blocks fresh start.
            let pre_rej = ScriptedStore {
                pre_snapshot: Some(EventLogSnapshot {
                    accepted: Vec::new(),
                    rejected: vec![ev_id],
                }),
                ..ScriptedStore::default()
            };
            let ps_pre = PersistedState::new(pre_rej);
            prop_assert_eq!(ps_pre.ensure_empty_store_for_fresh_start(), Err(RuntimeError::StoreNotEmpty));
            // Preexisting history detected cached during apply_and_persist_with_origin.
            let mut ps_cached = PersistedState::new(ScriptedStore {
                pre_snapshot: Some(EventLogSnapshot { accepted: Vec::new(), rejected: vec![ev_id] }),
                ..ScriptedStore::default()
            });
            drop(ps_cached.apply_and_persist(
                symbiote_event_log::Proposal::<Command, ()>::new(ev_id, Command::PauseAdmissions),
                &contexts,
            ));
            prop_assert_eq!(ps_cached.ensure_empty_store_for_fresh_start(), Err(RuntimeError::StoreNotEmpty));
            // load_snapshot failure during apply_and_persist_with_origin.
            let mut ps_fail_load = PersistedState::new(ScriptedStore {
                fail_load: true,
                ..ScriptedStore::default()
            });
            prop_assert!(
                ps_fail_load
                    .apply_and_persist(
                        symbiote_event_log::Proposal::<Command, ()>::new(ev_id, Command::PauseAdmissions),
                        &contexts,
                    )
                    .is_err()
            );
        }

        #[test]
        fn coordinator_surface_commands_translation_errors_and_durable_recovery_invariants(
            salt_val in 1u64..=1_000_000,
        ) {
            let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                return Err(TestCaseError::fail("valid wf"));
            };
            let tag = GuardTag::const_new::<1>();
            let s1 = SessionId::const_new::<1>();
            let Some(salt_nz) = core::num::NonZeroU64::new(salt_val) else {
                return Err(TestCaseError::fail("non-zero salt"));
            };
            let Ok(salt) = SessionRunSalt::try_new(salt_nz) else {
                return Err(TestCaseError::fail("valid salt"));
            };

            // Run salt, artifact store, soft limits, accessors, and direct session commands.
            let base = Coordinator::with_context_sink(
                ScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                BindingTestWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                ConfigurableContextSink::default(),
            )
            .with_artifact_store(InMemoryArtifactStore::new());
            prop_assert_eq!(base.run_salt(), None);
            if let Ok(d) = symbiote_kernel::ArtifactDigest::from_bytes(b"x") {
                prop_assert!(matches!(
                    base.artifacts().get(&d),
                    crate::ArtifactLookup::Unavailable(_)
                ));
            }
            let Ok(mut coord) = base.with_run_salt(salt) else {
                return Err(TestCaseError::fail("with_run_salt before start"));
            };
            prop_assert_eq!(coord.run_salt(), Some(salt));
            let _ = coord.context_sink();
            let _ = coord.policy();
            let mut obs = RecordingSoftObserver::default();
            coord.observe_soft_limits(&mut obs);
            prop_assert_eq!(coord.max_stored_refusals_of_job(), 0);

            prop_assert!(coord.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            // with_run_salt / try_with_run_salt after start rejects with SessionAlreadyStarted.
            let Err((boxed, err)) = coord.try_with_run_salt(salt) else {
                return Err(TestCaseError::fail("expected SessionAlreadyStarted"));
            };
            prop_assert_eq!(err, RuntimeError::Kernel(KernelError::SessionAlreadyStarted));
            coord = *boxed;

            // update_session_context, pause/resume_session_admissions, inject_session_guidance up to QueueFull.
            let Ok(ext_ctx) = Context::try_new(vec![42u16]) else {
                return Err(TestCaseError::fail("valid ctx"));
            };
            prop_assert!(coord.update_session_context(s1, ext_ctx).is_ok());
            prop_assert!(coord.pause_session_admissions(s1).is_ok());
            prop_assert_eq!(coord.session_steering_state(s1), Some(CoordinatorSteeringState::Paused));
            prop_assert!(coord.resume_session_admissions(s1).is_ok());
            prop_assert_eq!(coord.session_steering_state(s1), Some(CoordinatorSteeringState::Running));
            for i in 0..MAX_PENDING_STEERING_GUIDANCE {
                let Ok(g) = SteeringGuidance::try_new(format!("sg-{i}")) else {
                    return Err(TestCaseError::fail("valid guidance"));
                };
                prop_assert!(coord.inject_session_guidance(s1, g).is_ok());
            }
            if let Ok(extra) = SteeringGuidance::try_new("sg-overflow".to_owned()) {
                prop_assert_eq!(
                    coord.inject_session_guidance(s1, extra),
                    Err(RuntimeError::Steering(SteeringError::QueueFull {
                        max: MAX_PENDING_STEERING_GUIDANCE,
                    }))
                );
            }

            // Create job (Created phase), test translate_worker_report on Created failure,
            // then submit & start job, test translate_worker_report Succeeded error paths.
            prop_assert!(matches!(coord.tick(), Ok(TickOutcome::Progressed(_))));
            let j1 = JobId::const_new::<1>();
            let cat = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
            let mut tmp_ctxs = coord.contexts().clone();
            let mut tmp_sink = ConfigurableContextSink::default();
            let translated_created_fail = translate_worker_report(
                &coord.persisted,
                &cat,
                &mut tmp_ctxs,
                &mut tmp_sink,
                &WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError },
            );
            prop_assert_eq!(
                translated_created_fail,
                Ok((Command::MarkRunning { job: j1 }, None))
            );

            // Submit job -> dispatch, then mark Running.
            prop_assert!(matches!(coord.tick(), Ok(TickOutcome::Progressed(_))));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            prop_assert!(matches!(coord.tick(), Ok(TickOutcome::Progressed(_))));
            // Now j1 is Running: test translate_worker_report Succeeded edge cases.
            // 1. MissingContext in derive_effective_input -> Err(RuntimeError::Kernel(_)).
            let mut empty_ctxs = ContextStore::<u16>::new();
            let missing_ctx_tr = translate_worker_report(
                &coord.persisted,
                &cat,
                &mut empty_ctxs,
                &mut tmp_sink,
                &WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                },
            );
            prop_assert!(matches!(missing_ctx_tr, Err(RuntimeError::Kernel(_))), "missing ctx error");
            // 2. Context extend overflow -> ReportFailure(ValidationRejected).
            let huge_delta = vec![7u16; MAX_CONTEXT_ITEMS + 1];
            prop_assert_eq!(
                translate_worker_report(
                    &coord.persisted,
                    &cat,
                    &mut tmp_ctxs,
                    &mut tmp_sink,
                    &WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: huge_delta,
                        expansion: None,
                    },
                ),
                Ok((Command::ReportFailure { job: j1, reason: FailureKind::ValidationRejected }, None))
            );
            // 3. context_sink permanent record error -> ValidationRejected; transient error -> Err(Store).
            let mut perm_sink = ConfigurableContextSink {
                fail_persist: Some(StoreError::InvalidRecord(
                    InvalidRecordReason::SuccessMetadataOnOtherFact,
                )),
                ..ConfigurableContextSink::default()
            };
            prop_assert_eq!(
                translate_worker_report(
                    &coord.persisted,
                    &cat,
                    &mut tmp_ctxs,
                    &mut perm_sink,
                    &WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![101],
                        expansion: None,
                    },
                ),
                Ok((Command::ReportFailure { job: j1, reason: FailureKind::ValidationRejected }, None))
            );
            let mut trans_sink = ConfigurableContextSink {
                fail_persist: Some(StoreError::LockHeld),
                ..ConfigurableContextSink::default()
            };
            prop_assert_eq!(
                translate_worker_report(
                    &coord.persisted,
                    &cat,
                    &mut tmp_ctxs,
                    &mut trans_sink,
                    &WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![102],
                        expansion: None,
                    },
                ),
                Err(RuntimeError::Store(StoreError::LockHeld))
            );
            let mut ensure_sink = ConfigurableContextSink {
                fail_ensure: Some(StoreError::LockHeld),
                ..ConfigurableContextSink::default()
            };
            prop_assert_eq!(
                translate_worker_report(
                    &coord.persisted,
                    &cat,
                    &mut tmp_ctxs,
                    &mut ensure_sink,
                    &WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![103],
                        expansion: None,
                    },
                ),
                Err(RuntimeError::Store(StoreError::LockHeld))
            );

            // UnownedJobWitness::into_cancelled_in_doubt on Running -> InvalidPhaseTransition;
            // on InDoubt without cancel -> CancelNotRequested; then with cancel -> Ok.
            if let Ok(w_run) = UnownedJobWitness::probe(j1, WorkerJobOwnership::Unknown) {
                let phase_err = w_run.into_cancelled_in_doubt(coord.view());
                prop_assert!(
                    matches!(
                        phase_err,
                        Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition { .. }))
                    ),
                    "expected InvalidPhaseTransition"
                );
            }
            prop_assert!(coord.mark_in_doubt(j1).is_ok());
            prop_assert_eq!(
                coord.resolve_in_doubt_cancelled(j1),
                Err(RuntimeError::Kernel(KernelError::CancelNotRequested(j1)))
            );
            // record_retry_evidence directly via Coordinator.
            prop_assert!(
                coord
                    .record_retry_evidence(
                        j1,
                        RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>()),
                    )
                    .is_ok()
            );
            // Pending worker report blocks direct commands (unacknowledged on worker).
            coord.worker_mut().unacked = Some(WorkerReport::LateNotification {
                job: j1,
                detail: "hold".to_owned(),
            });
            prop_assert_eq!(
                coord.pause_admissions(),
                Err(RuntimeError::PendingWorkerReport(j1))
            );
            coord.worker_mut().unacked = None;

            // Reconcile back to Running, request cancel, mark InDoubt again, then resolve_in_doubt_cancelled.
            coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
            prop_assert!(matches!(coord.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(coord.request_cancel(j1).is_ok());
            prop_assert!(coord.mark_in_doubt(j1).is_ok());
            prop_assert!(coord.resolve_in_doubt_cancelled(j1).is_ok());

            // verify_worker_binding & recover_with_context_sink / try_recover_with_context_sink.
            let clean_worker = BindingTestWorker::default();
            let verified = Coordinator::<
                u16,
                ScriptedStore,
                InMemoryPatternCatalog<CapabilityId, GuardTag>,
                BindingTestWorker,
                DeterministicEnv,
                CausalFifoRanker,
                ConfigurableContextSink,
            >::verify_worker_binding(coord.store(), coord.contexts(), &clean_worker);
            prop_assert_eq!(verified, Ok(coord.session_binding()));

            let rec_ok = Coordinator::recover_with_context_sink(
                ScriptedStore { inner: coord.store().inner.clone(), ..ScriptedStore::default() },
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                BindingTestWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
                ConfigurableContextSink::default(),
            );
            prop_assert!(rec_ok.is_ok());

            // try_recover_with_context_sink error paths: sink failure and cursor failure on unacked reconcile.
            let rec_sink_err = Coordinator::try_recover_with_context_sink(
                ScriptedStore { inner: coord.store().inner.clone(), ..ScriptedStore::default() },
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                BindingTestWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
                ConfigurableContextSink {
                    fail_ensure: Some(StoreError::LockHeld),
                    ..ConfigurableContextSink::default()
                },
            );
            prop_assert!(matches!(rec_sink_err, Err((_, RuntimeError::Store(StoreError::LockHeld)))));

            // Complete session after linear completion via direct complete_session.
            let mut coord_comp = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                BindingTestWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
            );
            prop_assert!(coord_comp.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            // Tick CreateJob + SubmitJob
            prop_assert!(matches!(coord_comp.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(matches!(coord_comp.tick(), Ok(TickOutcome::Progressed(_))));
            let succeeded_rep = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec![1],
                expansion: None,
            };
            coord_comp.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            coord_comp.worker_mut().reports.push_back(succeeded_rep.clone());
            prop_assert!(matches!(coord_comp.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(matches!(coord_comp.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(coord_comp.complete_session(s1).is_ok());

            // Recovery with already-persisted unacked report + cursor persistence error returns Err((worker, err)).
            // Use an unsequenced already-persisted report for RetainedUnresolved vs sequenced for cursor error.
            let mut cursor_store = coord_comp.store().clone();
            prop_assert!(
                cursor_store
                    .persist_job_report_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<6>()))
                    .is_ok()
            );
            // Also verify RetainedUnresolved on recovery when worker holds an unpersisted unacked report.
            let rec_retained = Coordinator::try_recover_with_context_sink(
                ScriptedStore { inner: coord_comp.store().clone(), ..ScriptedStore::default() },
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                BindingTestWorker {
                    unacked: Some(WorkerReport::LateNotification {
                        job: j1,
                        detail: "still-unpersisted".to_owned(),
                    }),
                    ..BindingTestWorker::default()
                },
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                coord_comp.contexts().clone(),
                ConfigurableContextSink::default(),
            );
            prop_assert!(rec_retained.is_ok());
            // Recovery fails cleanly when load_snapshot fails.
            let rec_load_err = Coordinator::try_recover_with_context_sink(
                ScriptedStore { fail_load: true, ..ScriptedStore::default() },
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                BindingTestWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                coord_comp.contexts().clone(),
                ConfigurableContextSink::default(),
            );
            prop_assert!(rec_load_err.is_err());
            // Recovery with consumed seq whose cursor needs advance + fail_cursor -> returns Err((worker, err)).
            let rec_unacked_err = Coordinator::try_recover_with_context_sink(
                ScriptedStore {
                    inner: cursor_store,
                    fail_cursor: true,
                    ..ScriptedStore::default()
                },
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                BindingTestWorker {
                    unacked: Some(succeeded_rep),
                    unacked_seq: Some(JobReportSeq::const_new::<5>()),
                    ..BindingTestWorker::default()
                },
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                coord_comp.contexts().clone(),
                ConfigurableContextSink::default(),
            );
            // Cursor is already Next(6) which covers seq 5 -> recovery succeeds and acknowledges!
            prop_assert!(rec_unacked_err.is_ok());

            // verify_worker_binding propagates store error & binding incompatibility.
            let verify_store_err = Coordinator::<
                u16,
                ScriptedStore,
                InMemoryPatternCatalog<CapabilityId, GuardTag>,
                BindingTestWorker,
                DeterministicEnv,
                CausalFifoRanker,
                ConfigurableContextSink,
            >::verify_worker_binding(
                &ScriptedStore { fail_load: true, ..ScriptedStore::default() },
                coord.contexts(),
                &BindingTestWorker::default(),
            );
            prop_assert!(verify_store_err.is_err());
            let bad_binding = SessionBinding::new(
                SessionId::const_new::<99>(),
                SessionOriginDigest::from_u128(0xDEAD),
            );
            let verify_bind_err = Coordinator::<
                u16,
                ScriptedStore,
                InMemoryPatternCatalog<CapabilityId, GuardTag>,
                BindingTestWorker,
                DeterministicEnv,
                CausalFifoRanker,
                ConfigurableContextSink,
            >::verify_worker_binding(
                coord.store(),
                coord.contexts(),
                &BindingTestWorker { binding: Some(bad_binding), ..BindingTestWorker::default() },
            );
            prop_assert!(verify_bind_err.is_err());

            // Also cover durable contexts constructors behind serde feature.
            #[cfg(feature = "serde")]
            {
                let tmp = std::env::temp_dir().join(format!(
                    "symbiote-coord-durable-prop-{}-{salt_val:x}",
                    std::process::id()
                ));
                drop(std::fs::remove_dir_all(&tmp));
                if let Ok(durable) = crate::DurableContextStore::<u16>::open(&tmp) {
                    let mut c_dur = Coordinator::with_durable_contexts(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        BindingTestWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        durable,
                    );
                    prop_assert!(c_dur.start_session(s1, wf, Context::empty(), tag).is_ok());
                    let snap_store = c_dur.store().clone();
                    drop(c_dur);
                    if let Ok(durable2) = crate::DurableContextStore::<u16>::open(&tmp) {
                        let rec = Coordinator::recover_with_durable_contexts(
                            snap_store,
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            BindingTestWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                            durable2,
                        );
                        prop_assert!(rec.is_ok());
                    }
                }
                drop(std::fs::remove_dir_all(&tmp));
            }
        }
    }
}

mod coordinator_reconcile_and_tick_contracts {
    use std::collections::{BTreeMap, VecDeque};

    use proptest::prelude::*;
    use symbiote_atlas::{
        InMemoryPatternCatalog, ModelName, Pattern, PatternCatalog, PatternId, PatternVersion,
        sequence,
    };
    use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore, MAX_CONTEXT_ITEMS};
    use symbiote_event_log::{Accepted, EventCapacity, EventId, LocalSeq, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, CompositeEntryRejectionReason, EpochMillis, ExecutionState, Fact,
        FailureKind, JobId, JobPhase, KernelError, MAX_LATE_NOTIFICATIONS_PER_JOB,
        MAX_PENDING_STEERING_GUIDANCE, MAX_RETRY_EVIDENCE_PER_JOB, ROOT_SCOPE_ID,
        RetrySafetyEvidence, RetryWitnessId, RevisionId, ScopeInstanceId, SessionId,
        SteeringGuidance,
    };
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, PortKind, Transition, TransitionId, WorkflowNet,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::super::digest::compute_worker_report_digest;
    use super::super::errors::{
        MAX_CANCEL_TERMINAL_WAIT_MILLIS, MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK,
        ReportDropCause, ReportRefusalReason, RuntimeError, TickOutcome, WORKER_PRODUCER,
    };
    use super::super::persisted::PersistedState;
    use super::super::reconcile::{
        UnackedReconcileOutcome, check_cancel_terminal_overdue, classify_sequenced_number_record,
        collect_retired_jobs, compute_worker_report_cursors, coordinator_refusal_room,
        drop_report_disposition, fact_worker_report_job, fence_worker_job,
        find_expired_cancel_observed_job, in_doubt_held_report, init_cancel_terminal_deadlines,
        is_capped_droppable_report, is_capped_late_notification, is_capped_numbered_behind_pending,
        is_capped_retry_evidence, is_unacknowledged_report_already_persisted_dyn,
        last_phase_change, last_phase_transition_for_job, max_stored_refusals, merge_worker_cursor,
        next_phase_for_job_fact, phase_before_fact_for_job, queue_held_report,
        reconcile_persisted_unacknowledged_report, record_cancel_terminal_deadline,
        record_stored_refusal, redeliver_outstanding_cancels, reused_number_job,
        unsequenced_report_waits_in_queue,
    };
    use super::super::report_translate::translate_worker_report;
    use super::super::{Coordinator, PendingWorkerReport, SettledReport};
    use crate::SteeringError;
    use crate::artifact_store::{ArtifactLookup, ArtifactStore, ArtifactStoreError};
    use crate::domain::{
        ArtifactStatus, InvalidRecordReason, JobReportCursor, JobReportSeq, SessionBinding,
        StoreCapacityResource, StoreIoErrorKind, StoreIoOp, WorkerJobOwnership, WorkerReportDigest,
        WorkerRetentionState, WorkerSessionError, WorkerSessionSlot,
    };
    use crate::env::{DeterministicEnv, EnvError, RuntimeEnv};
    use crate::event_store::{
        AcceptedReportMetadata, ContextStoreSink, EventLogSnapshot, EventLogStore,
        ExpansionProposalIdentity, InMemoryEventLogStore, StoreError,
    };
    use crate::held_report::{HeldReport, NumberRecord};
    use crate::job_watch::ReportOrigin;
    use crate::producer::{ProducerProvenance, ProviderName, RecordedProducer};
    use crate::refusal_limit::{MAX_STORED_REFUSALS_PER_JOB, RefusalLimit};
    use crate::worker::{
        CancelSignal, DispatchedJob, ExpansionProposal, SequencedWorkerReport, WorkerError,
        WorkerPort, WorkerReport,
    };

    #[derive(Clone, Default, PartialEq, Eq, Hash, Debug)]
    struct LargeItem(Vec<u8>);

    impl ContextItemBytes for LargeItem {
        fn context_item_bytes(&self) -> usize {
            self.0.len()
        }

        fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
            sink(&self.0);
        }
    }

    #[derive(Default)]
    struct FailingArtifactStore {
        fail_put: bool,
        inner: crate::InMemoryArtifactStore,
    }

    impl ArtifactStore for FailingArtifactStore {
        fn put(
            &mut self,
            bytes: &[u8],
        ) -> Result<symbiote_kernel::ArtifactDigest, ArtifactStoreError> {
            if self.fail_put {
                Err(ArtifactStoreError::Backend("disk full".to_owned()))
            } else {
                self.inner.put(bytes)
            }
        }

        fn get(&self, digest: &symbiote_kernel::ArtifactDigest) -> ArtifactLookup {
            if self.fail_put {
                ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
            } else {
                self.inner.get(digest)
            }
        }
    }

    #[derive(Default)]
    struct FaultContextSink<Item> {
        fail_persist: Option<StoreError>,
        fail_ensure: Option<StoreError>,
        _marker: core::marker::PhantomData<Item>,
    }

    impl<Item> ContextStoreSink<Item> for FaultContextSink<Item> {
        fn persist_context(
            &mut self,
            _id: ContextId,
            _context: &Context<Item>,
        ) -> Result<(), StoreError> {
            if let Some(err) = self.fail_persist { Err(err) } else { Ok(()) }
        }

        fn ensure_persisted(
            &mut self,
            _id: ContextId,
            _context: &Context<Item>,
        ) -> Result<(), StoreError> {
            if let Some(err) = self.fail_ensure { Err(err) } else { Ok(()) }
        }
    }

    #[derive(Default)]
    struct FullScriptedStore {
        inner: InMemoryEventLogStore,
        fail_load: bool,
        fail_cursor: bool,
        fail_accept_once: Option<StoreError>,
        fail_accept_always: Option<StoreError>,
        fail_reject_once: Option<StoreError>,
        fail_duplicate_next: bool,
        pre_snapshot: Option<EventLogSnapshot>,
    }

    impl EventLogStore for FullScriptedStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            if self.fail_load {
                return Err(StoreError::Io {
                    op: StoreIoOp::ReadFile,
                    kind: StoreIoErrorKind::Interrupted,
                });
            }
            if let Some(snap) = &self.pre_snapshot {
                return Ok(snap.clone());
            }
            self.inner.load_snapshot()
        }

        fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
            self.persist_accepted_with_metadata(event, &AcceptedReportMetadata::default())
        }

        fn persist_accepted_with_metadata(
            &mut self,
            event: &Accepted<Fact>,
            metadata: &AcceptedReportMetadata,
        ) -> Result<(), StoreError> {
            if self.fail_duplicate_next {
                self.fail_duplicate_next = false;
                return Err(StoreError::DuplicateEvent(event.id()));
            }
            if let Some(err) = self.fail_accept_once.take() {
                return Err(err);
            }
            if let Some(err) = self.fail_accept_always {
                return Err(err);
            }
            self.inner.persist_accepted_with_metadata(event, metadata)
        }

        fn accepted_report_metadata(&self, event_id: EventId) -> Option<AcceptedReportMetadata> {
            self.inner.accepted_report_metadata(event_id)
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
            if let Some(err) = self.fail_reject_once.take() {
                return Err(err);
            }
            self.inner.persist_rejected_with_cursor(id, reason, cursor)
        }

        fn persist_job_report_cursor(
            &mut self,
            job: JobId,
            cursor: JobReportCursor,
        ) -> Result<(), StoreError> {
            if self.fail_cursor {
                return Err(StoreError::Io {
                    op: StoreIoOp::WriteFile,
                    kind: StoreIoErrorKind::Interrupted,
                });
            }
            self.inner.persist_job_report_cursor(job, cursor)
        }

        fn job_report_cursors(&self) -> BTreeMap<JobId, JobReportCursor> {
            self.inner.job_report_cursors()
        }
    }

    #[derive(Default)]
    struct FullScriptedWorker<Item> {
        session: WorkerSessionSlot,
        reports: VecDeque<(WorkerReport<Item>, Option<JobReportSeq>)>,
        unacked: Option<(WorkerReport<Item>, Option<JobReportSeq>)>,
        cancels: Vec<(JobId, CancelSignal)>,
        owned_jobs: std::collections::BTreeSet<JobId>,
        reject_dispatch_once: bool,
        now_ms: Option<EpochMillis>,
        deadline_ms: Option<EpochMillis>,
        recorded_prov: bool,
        restored_cursors: BTreeMap<JobId, JobReportCursor>,
    }

    impl<Item: Clone + PartialEq> WorkerPort<Item> for FullScriptedWorker<Item> {
        fn dispatch(&mut self, job: DispatchedJob<Item>) -> Result<(), WorkerError> {
            if self.reject_dispatch_once {
                self.reject_dispatch_once = false;
                return Err(WorkerError::DispatchRejected("temp-reject".to_owned()));
            }
            let _ = self.owned_jobs.insert(job.job_id);
            Ok(())
        }

        fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
            self.cancels.push((job, signal));
        }

        fn poll_report(&mut self) -> Option<WorkerReport<Item>> {
            self.unacked.take().or_else(|| self.reports.pop_front()).map(|(r, _)| r)
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<Item>> {
            if self.unacked.is_none() {
                self.unacked = self.reports.pop_front();
            }
            self.unacked.as_ref().map(|(r, _)| r.clone())
        }

        fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<Item>> {
            None
        }

        fn acknowledge_report(&mut self, job: JobId) {
            if self.unacked.as_ref().is_some_and(|(r, _)| r.job_id() == job) {
                self.unacked = None;
            }
        }

        fn unacknowledged_report(&self) -> Option<WorkerReport<Item>> {
            self.unacked.as_ref().map(|(r, _)| r.clone())
        }

        fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
            self.unacked.as_ref().and_then(|(_, s)| *s)
        }

        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.owned_jobs.contains(&job) {
                WorkerJobOwnership::Owned
            } else {
                WorkerJobOwnership::Unknown
            }
        }

        fn next_job_deadline(&self, _target: crate::JobDeadlineTarget) -> Option<EpochMillis> {
            self.deadline_ms
        }

        fn current_epoch_millis(&self) -> Option<EpochMillis> {
            self.now_ms
        }

        fn session_binding(&self) -> Option<SessionBinding> {
            self.session.binding()
        }

        fn retention_state(&self) -> WorkerRetentionState {
            crate::retention_state_from_unacknowledged(self.unacked.is_some())
        }

        fn verify_session_binding(
            &self,
            expected: SessionBinding,
        ) -> Result<(), WorkerSessionError> {
            crate::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }

        fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
            self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
        }

        fn session_initial_context(&self) -> Option<&Context<Item>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<Item>,
        ) -> Result<(), WorkerSessionError> {
            crate::verify_worker_session_context_match(
                self.verify_session_binding(expected),
                self.session_binding(),
                self.session_initial_context().is_none_or(|c| c == initial_context),
                expected,
            )
        }

        fn bind_session_with_context(
            &mut self,
            binding: SessionBinding,
            initial_context: &Context<Item>,
        ) -> Result<(), WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }

        fn producer_provenance(&self, _job: &DispatchedJob<Item>) -> ProducerProvenance {
            if self.recorded_prov
                && let Ok(prov) = ProviderName::try_new("codex".to_owned())
                && let Ok(model) = ModelName::try_new("gpt-5".to_owned())
            {
                ProducerProvenance::Recorded(RecordedProducer::new(
                    prov,
                    Some(model),
                    Some(b"sys".to_vec()),
                    b"user".to_vec(),
                ))
            } else {
                ProducerProvenance::Synthetic
            }
        }

        fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
            let _ = self.restored_cursors.insert(job, cursor);
        }

        fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
    }

    fn build_two_input_composite_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p_in = PlaceId::const_new::<1>();
        let left_start = PlaceId::const_new::<2>();
        let right_start = PlaceId::const_new::<3>();
        let p_a = PlaceId::const_new::<4>();
        let p_b = PlaceId::const_new::<5>();
        let p_out = PlaceId::const_new::<6>();
        let tag = GuardTag::const_new::<1>();
        let t_split = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::new(p_in, PortKind::Dependency, Some(tag))],
            vec![left_start, right_start],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t_a = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::new(left_start, PortKind::Dependency, Some(tag))],
            vec![p_a],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t_b = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::new(right_start, PortKind::Dependency, Some(tag))],
            vec![p_b],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let child = sequence(vec![CapabilityId::const_new::<4>()]).ok()?;
        let t_comp = Transition::try_composite(
            TransitionId::const_new::<4>(),
            vec![
                InputPort::new(p_a, PortKind::Dependency, Some(tag)),
                InputPort::new(p_b, PortKind::Dependency, Some(tag)),
            ],
            vec![p_out],
            child,
        )
        .ok()?;
        let net = PetriNet::try_new(
            vec![p_in, left_start, right_start, p_a, p_b, p_out],
            vec![t_split, t_a, t_b, t_comp],
        )
        .ok()?;
        WorkflowNet::try_new(net, p_in, p_out, Vec::new()).ok()
    }

    fn build_simple_composite_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p_in = PlaceId::const_new::<1>();
        let p_out = PlaceId::const_new::<2>();
        let tag = GuardTag::const_new::<1>();
        let child = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        let t_comp = Transition::try_composite(
            TransitionId::const_new::<1>(),
            vec![InputPort::new(p_in, PortKind::Dependency, Some(tag))],
            vec![p_out],
            child,
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p_in, p_out], vec![t_comp]).ok()?;
        WorkflowNet::try_new(net, p_in, p_out, Vec::new()).ok()
    }

    fn build_two_input_atomic_wf() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p_in = PlaceId::const_new::<1>();
        let left_start = PlaceId::const_new::<2>();
        let right_start = PlaceId::const_new::<3>();
        let p_a = PlaceId::const_new::<4>();
        let p_b = PlaceId::const_new::<5>();
        let p_out = PlaceId::const_new::<6>();
        let tag = GuardTag::const_new::<1>();
        let t_split = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::new(p_in, PortKind::Dependency, Some(tag))],
            vec![left_start, right_start],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let t_a = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::new(left_start, PortKind::Dependency, Some(tag))],
            vec![p_a],
            CapabilityId::const_new::<2>(),
        )
        .ok()?;
        let t_b = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::new(right_start, PortKind::Dependency, Some(tag))],
            vec![p_b],
            CapabilityId::const_new::<3>(),
        )
        .ok()?;
        let t_join = Transition::try_atomic(
            TransitionId::const_new::<4>(),
            vec![
                InputPort::new(p_a, PortKind::Dependency, Some(tag)),
                InputPort::new(p_b, PortKind::Dependency, Some(tag)),
            ],
            vec![p_out],
            CapabilityId::const_new::<4>(),
        )
        .ok()?;
        let net = PetriNet::try_new(
            vec![p_in, left_start, right_start, p_a, p_b, p_out],
            vec![t_split, t_a, t_b, t_join],
        )
        .ok()?;
        WorkflowNet::try_new(net, p_in, p_out, Vec::new()).ok()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn reconcile_helpers_cover_all_classification_dedup_cursor_cap_and_unacked_branches(
            now_raw in 10_000u64..=100_000,
        ) {
            let tag = GuardTag::const_new::<1>();
            let s1 = SessionId::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let seq1 = JobReportSeq::const_new::<1>();
            let seq2 = JobReportSeq::const_new::<2>();
            let Ok(ev1) = EventId::try_new(1, 1) else { return Err(TestCaseError::fail("ev1")); };
            let Ok(ev2) = EventId::try_new(2, 1) else { return Err(TestCaseError::fail("ev2")); };
            let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                return Err(TestCaseError::fail("wf"));
            };
            let Ok(inline_wf) = sequence(vec![CapabilityId::const_new::<2>()]) else {
                return Err(TestCaseError::fail("inline_wf"));
            };
            let Ok(other_wf) = sequence(vec![CapabilityId::const_new::<3>()]) else {
                return Err(TestCaseError::fail("other_wf"));
            };
            let Ok(pat_id) = PatternId::try_new("p/reconcile".to_owned()) else {
                return Err(TestCaseError::fail("pat_id"));
            };
            let Ok(other_pat_id) = PatternId::try_new("p/other".to_owned()) else {
                return Err(TestCaseError::fail("other_pat_id"));
            };
            let v1 = PatternVersion::const_new::<1>();
            let v2 = PatternVersion::const_new::<2>();
            let mut cat = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
            drop(cat.register(Pattern::new(pat_id.clone(), v1, inline_wf.clone())));
            drop(cat.register(Pattern::new(pat_id.clone(), v2, other_wf.clone())));

            // 1. next_phase_for_job_fact & fact_worker_report_job across every Fact variant.
            let cid = ContextId::const_new::<1>();
            let fact_phases: Vec<(Fact, Option<JobPhase>, Option<JobId>)> = vec![
                (
                    Fact::JobCreated {
                        scope: ROOT_SCOPE_ID,
                        revision: RevisionId::const_new::<1>(),
                        job: j1,
                        transition: TransitionId::const_new::<1>(),
                        input_tokens: Vec::new(),
                        causes: Vec::new(),
                    },
                    Some(JobPhase::Created),
                    None,
                ),
                (
                    Fact::JobRetried {
                        superseded: j2,
                        replacement: j1,
                        evidence_event: ev1,
                        causes: Vec::new(),
                    },
                    Some(JobPhase::Created),
                    None,
                ),
                (
                    Fact::JobRetried {
                        superseded: j1,
                        replacement: j2,
                        evidence_event: ev1,
                        causes: Vec::new(),
                    },
                    Some(JobPhase::Retried),
                    None,
                ),
                (
                    Fact::JobSubmitted {
                        job: j1,
                        deadline_epoch_ms: None,
                        producer_descriptor_id: None,
                        consumed_guidance_count: None,
                        causes: Vec::new(),
                    },
                    Some(JobPhase::Submitted),
                    None,
                ),
                (Fact::JobRunning { job: j1, causes: Vec::new() }, Some(JobPhase::Running), Some(j1)),
                (Fact::JobInDoubt { job: j1, causes: Vec::new() }, Some(JobPhase::InDoubt), Some(j1)),
                (
                    Fact::CancelAcknowledged { job: j1, causes: Vec::new() },
                    Some(JobPhase::CancelObserved),
                    Some(j1),
                ),
                (
                    Fact::JobSucceeded {
                        job: j1,
                        outcome: tag,
                        output_context_id: cid,
                        proposed_expansion: None,
                        causes: Vec::new(),
                    },
                    Some(JobPhase::Succeeded),
                    Some(j1),
                ),
                (
                    Fact::JobFailed {
                        job: j1,
                        reason: FailureKind::CapabilityError,
                        causes: Vec::new(),
                    },
                    Some(JobPhase::Failed),
                    Some(j1),
                ),
                (Fact::JobCancelled { job: j1, causes: Vec::new() }, Some(JobPhase::Cancelled), Some(j1)),
                (
                    Fact::RetryEvidenceRecorded {
                        job: j1,
                        evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>()),
                        causes: Vec::new(),
                    },
                    None,
                    Some(j1),
                ),
                (
                    Fact::LateNotificationRecorded {
                        job: j1,
                        detail: "late".to_owned(),
                        causes: Vec::new(),
                    },
                    None,
                    Some(j1),
                ),
                (Fact::AdmissionsPaused { session: None, causes: Vec::new() }, None, None),
            ];
            for (fact, expected_phase, expected_worker_job) in &fact_phases {
                prop_assert_eq!(next_phase_for_job_fact(fact, j1), *expected_phase);
                prop_assert_eq!(next_phase_for_job_fact(fact, j3), None);
                prop_assert_eq!(fact_worker_report_job(fact), *expected_worker_job);
            }

            // 2. collect_retired_jobs, fence_worker_job, redeliver_outstanding_cancels,
            //    record/init/check_cancel_terminal_overdue, find_expired_cancel_observed_job.
            let mut state = ExecutionState::new();
            let mut contexts = ContextStore::<u16>::new();
            let Ok(init_ctx) = contexts.intern(Context::empty()) else {
                return Err(TestCaseError::fail("intern"));
            };
            let Ok(out_ctx_id) = contexts.intern(Context::try_new(vec![7u16]).unwrap_or_else(|_| Context::empty())) else {
                return Err(TestCaseError::fail("intern out"));
            };
            let mut env = DeterministicEnv::new();
            let mut apply_cmd = |st: &mut ExecutionState, prod: symbiote_event_log::ProducerId, cmd: Command| -> Result<Accepted<Fact>, ()> {
                let id = env.next_event_id(prod).map_err(|_| ())?;
                match st.apply_with_contexts_and_persist(Proposal::<Command, ()>::new(id, cmd), &contexts, |_| Ok::<(), ()>(())) {
                    Ok(Ok(acc)) => Ok(acc),
                    _ => Err(()),
                }
            };
            let Ok(_) = apply_cmd(
                &mut state,
                super::super::COORDINATOR_PRODUCER,
                Command::StartSession {
                    session: s1,
                    workflow: wf.clone(),
                    initial_context_id: init_ctx,
                    entry_outcome: tag,
                    run_salt: None,
                },
            ) else { return Err(TestCaseError::fail("start")); };
            let Some(ready) = state.view().ready_atomic_transitions().into_iter().next() else {
                return Err(TestCaseError::fail("ready"));
            };
            let Ok(_) = apply_cmd(
                &mut state,
                super::super::COORDINATOR_PRODUCER,
                Command::CreateJob {
                    scope: ready.scope,
                    job: j1,
                    transition: ready.transition,
                    selected_indices: ready.selected_indices,
                },
            ) else { return Err(TestCaseError::fail("create")); };
            let dl = EpochMillis::from_millis(now_raw);
            let Ok(_) = apply_cmd(
                &mut state,
                super::super::COORDINATOR_PRODUCER,
                Command::SubmitJob { job: j1, deadline_epoch_ms: Some(dl), producer_descriptor_id: None },
            ) else { return Err(TestCaseError::fail("submit")); };
            let Ok(_) = apply_cmd(
                &mut state,
                WORKER_PRODUCER,
                Command::MarkRunning { job: j1 },
            ) else { return Err(TestCaseError::fail("running")); };
            let Ok(cancel_acc) = apply_cmd(
                &mut state,
                super::super::COORDINATOR_PRODUCER,
                Command::RequestCancel { job: j1 },
            ) else { return Err(TestCaseError::fail("req cancel")); };
            let Ok(_) = apply_cmd(
                &mut state,
                WORKER_PRODUCER,
                Command::AcknowledgeCancel { job: j1, cancel_event: cancel_acc.id() },
            ) else { return Err(TestCaseError::fail("ack cancel")); };

            // CancelObserved deadline checks.
            prop_assert_eq!(find_expired_cancel_observed_job(state.view(), EpochMillis::from_millis(now_raw - 1)), None);
            prop_assert_eq!(find_expired_cancel_observed_job(state.view(), dl), Some(j1));
            let mut deadlines = init_cancel_terminal_deadlines(state.view(), Some(dl));
            prop_assert!(deadlines.contains_key(&j1));
            record_cancel_terminal_deadline(&mut deadlines, j1, None);
            // Progressing tick bypasses overdue check; non-progressing tick with None clock returns Ok;
            // non-progressing before deadline returns Ok; at/past deadline returns Err(CancelTerminalOverdue).
            prop_assert_eq!(
                check_cancel_terminal_overdue(state.view(), &mut deadlines, None, TickOutcome::Idle),
                Ok(TickOutcome::Idle)
            );
            prop_assert_eq!(
                check_cancel_terminal_overdue(state.view(), &mut deadlines, Some(dl), TickOutcome::Idle),
                Ok(TickOutcome::Idle)
            );
            let past = dl.saturating_add_millis(MAX_CANCEL_TERMINAL_WAIT_MILLIS);
            prop_assert_eq!(
                check_cancel_terminal_overdue(state.view(), &mut deadlines, Some(past), TickOutcome::Idle),
                Err(RuntimeError::CancelTerminalOverdue(j1))
            );
            // Fence & redeliver outstanding cancels.
            let mut spy = FullScriptedWorker::<u16>::default();
            fence_worker_job(state.view(), &mut spy, j1);
            fence_worker_job(state.view(), &mut spy, j2);
            redeliver_outstanding_cancels(state.view(), &mut spy);
            prop_assert!(spy.cancels.iter().any(|(j, s)| *j == j1 && matches!(s, CancelSignal::Requested(_))));
            prop_assert!(spy.cancels.iter().any(|(j, s)| *j == j2 && matches!(s, CancelSignal::FenceRetired)));

            // 3. Pure helper coverage: reused_number_job, drop_report_disposition, queue_held_report,
            //    merge_worker_cursor, max_stored_refusals, coordinator_refusal_room, record_stored_refusal,
            //    unsequenced_report_waits_in_queue, in_doubt_held_report, is_capped_numbered_behind_pending,
            //    classify_sequenced_number_record, compute_worker_report_cursors.
            let next2 = JobReportCursor::Next(seq2);
            let held_same = HeldReport::Sequenced { seq: seq1, stored: Some(next2), record: NumberRecord::Same };
            let held_diff = HeldReport::Sequenced { seq: seq1, stored: Some(next2), record: NumberRecord::Different };
            let held_unk = HeldReport::Sequenced { seq: seq1, stored: Some(next2), record: NumberRecord::Unknown };
            let held_fresh = HeldReport::Sequenced { seq: seq2, stored: Some(next2), record: NumberRecord::Unknown };
            prop_assert_eq!(reused_number_job(held_diff, j1), Some(j1));
            prop_assert_eq!(reused_number_job(held_same, j1), None);
            prop_assert_eq!(reused_number_job(held_unk, j1), None);
            prop_assert_eq!(reused_number_job(held_fresh, j1), None);
            prop_assert!(drop_report_disposition(j1, held_fresh, false).is_none());
            let disp_diff = drop_report_disposition(j1, held_diff, false);
            prop_assert!(
                matches!(
                    disp_diff,
                    Some(SettledReport::Processed(TickOutcome::ReportDropped {
                        cause: ReportDropCause::NumberUsed { other_recorded: true, .. },
                        ..
                    }))
                ),
                "expected NumberUsed(other_recorded: true)"
            );
            let disp_unk = drop_report_disposition(j1, held_unk, false);
            prop_assert!(
                matches!(
                    disp_unk,
                    Some(SettledReport::Processed(TickOutcome::ReportDropped {
                        cause: ReportDropCause::NumberUsed { other_recorded: false, .. },
                        ..
                    }))
                ),
                "expected NumberUsed(other_recorded: false)"
            );
            prop_assert!(matches!(
                drop_report_disposition(j1, held_same, false),
                Some(SettledReport::Dropped)
            ));
            let disp_cap = drop_report_disposition(j1, HeldReport::Unsequenced { recorded: false }, true);
            prop_assert!(matches!(disp_cap, Some(SettledReport::Dropped)), "expected Dropped");

            prop_assert_eq!(merge_worker_cursor(None, next2), next2);
            prop_assert_eq!(merge_worker_cursor(Some(JobReportCursor::Next(seq1)), next2), next2);
            let mut q = VecDeque::<PendingWorkerReport<u16>>::new();
            let rep_doubt = WorkerReport::InDoubt { job: j1 };
            queue_held_report(&mut q, PendingWorkerReport::new(rep_doubt.clone(), None, ReportOrigin::Held));
            queue_held_report(&mut q, PendingWorkerReport::new(rep_doubt.clone(), None, ReportOrigin::Held));
            prop_assert_eq!(q.len(), 1);
            prop_assert!(unsequenced_report_waits_in_queue(&rep_doubt, &q));
            let rep_started = WorkerReport::<u16>::Started { job: j1 };
            prop_assert!(!unsequenced_report_waits_in_queue(&rep_started, &q));
            prop_assert!(is_capped_numbered_behind_pending(j1, Some(seq1), &q));
            prop_assert!(!is_capped_numbered_behind_pending(j2, Some(seq1), &q));
            prop_assert!(!is_capped_numbered_behind_pending(j1, None, &q));
            let _ = in_doubt_held_report(state.view(), j1);

            let mut refusals_map = BTreeMap::new();
            prop_assert_eq!(max_stored_refusals(&refusals_map), 0);
            record_stored_refusal(&mut refusals_map, j1, &ReportRefusalReason::RepeatedAcceptedId(ev1));
            record_stored_refusal(&mut refusals_map, j1, &ReportRefusalReason::RepeatedRejectedId(ev1));
            prop_assert_eq!(max_stored_refusals(&refusals_map), 0);
            record_stored_refusal(&mut refusals_map, j1, &ReportRefusalReason::DomainRejected(KernelError::UnknownJob(j1)));
            prop_assert_eq!(max_stored_refusals(&refusals_map), 1);
            let _ = coordinator_refusal_room(&refusals_map, state.view(), j1);

            // classify_sequenced_number_record: unconsumed, consumed+Unknown, consumed+Same, consumed+Different.
            let d_ok = WorkerReportDigest::from_u128(42);
            let d_other = WorkerReportDigest::from_u128(99);
            prop_assert_eq!(
                classify_sequenced_number_record(state.view(), None, &|_| None, j1, seq1, d_ok),
                HeldReport::Sequenced { seq: seq1, stored: None, record: NumberRecord::Unknown }
            );
            prop_assert_eq!(
                classify_sequenced_number_record(state.view(), Some(next2), &|_| None, j1, seq1, d_ok),
                HeldReport::Sequenced { seq: seq1, stored: Some(next2), record: NumberRecord::Unknown }
            );
            let meta_same = AcceptedReportMetadata {
                report_digest: Some(d_ok),
                job_report_cursor: Some((j1, next2)),
                ..AcceptedReportMetadata::default()
            };
            prop_assert_eq!(
                classify_sequenced_number_record(state.view(), Some(next2), &|_| Some(meta_same.clone()), j1, seq1, d_ok),
                HeldReport::Sequenced { seq: seq1, stored: Some(next2), record: NumberRecord::Same }
            );
            prop_assert_eq!(
                classify_sequenced_number_record(state.view(), Some(next2), &|_| Some(meta_same.clone()), j1, seq1, d_other),
                HeldReport::Sequenced { seq: seq1, stored: Some(next2), record: NumberRecord::Different }
            );
            let empty_store = InMemoryEventLogStore::new();
            let cursors_all = compute_worker_report_cursors(state.view(), &empty_store, &BTreeMap::new(), None);
            prop_assert!(cursors_all.contains_key(&j1));
            let cursors_removed = compute_worker_report_cursors(state.view(), &empty_store, &BTreeMap::new(), Some(j1));
            prop_assert!(!cursors_removed.contains_key(&j1));

            // 4. is_unacknowledged_report_already_persisted_dyn across all report variants and Succeeded branches.
            let mut state2 = ExecutionState::new();
            let Ok(_) = apply_cmd(
                &mut state2,
                super::super::COORDINATOR_PRODUCER,
                Command::StartSession {
                    session: s1,
                    workflow: wf.clone(),
                    initial_context_id: init_ctx,
                    entry_outcome: tag,
                    run_salt: None,
                },
            ) else { return Err(TestCaseError::fail("start2")); };
            let Some(r2) = state2.view().ready_atomic_transitions().into_iter().next() else {
                return Err(TestCaseError::fail("ready2"));
            };
            let Ok(_) = apply_cmd(
                &mut state2,
                super::super::COORDINATOR_PRODUCER,
                Command::CreateJob {
                    scope: r2.scope,
                    job: j1,
                    transition: r2.transition,
                    selected_indices: r2.selected_indices,
                },
            ) else { return Err(TestCaseError::fail("create2")); };
            let Ok(_) = apply_cmd(
                &mut state2,
                super::super::COORDINATOR_PRODUCER,
                Command::SubmitJob { job: j1, deadline_epoch_ms: None, producer_descriptor_id: None },
            ) else { return Err(TestCaseError::fail("submit2")); };
            let Ok(_) = apply_cmd(&mut state2, WORKER_PRODUCER, Command::MarkRunning { job: j1 }) else {
                return Err(TestCaseError::fail("run2"));
            };
            // Check Started persisted.
            let resolve_prop = |p: &ExpansionProposal| p.resolve(&cat);
            let resolve_exact = |id: &PatternId, ver: PatternVersion| cat.get(id, ver).map(|p| p.workflow().clone());
            let empty_m = BTreeMap::new();
            let empty_r = BTreeMap::new();
            let rep_late_x = WorkerReport::<u16>::LateNotification { job: j1, detail: "x".to_owned() };
            {
                let derive_fn = |job: JobId, ctxs: &ContextStore<u16>| state2.derive_effective_input(job, ctxs);
                prop_assert!(
                    is_unacknowledged_report_already_persisted_dyn(
                        state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn, &contexts, &empty_m, &empty_r,
                        &rep_started
                    ),
                    "Started persisted"
                );
                prop_assert!(
                    !is_unacknowledged_report_already_persisted_dyn(
                        state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn, &contexts, &empty_m, &empty_r,
                        &rep_doubt
                    ),
                    "InDoubt not matched"
                );
                prop_assert!(
                    !is_unacknowledged_report_already_persisted_dyn(
                        state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn, &contexts, &empty_m, &empty_r,
                        &rep_late_x
                    ),
                    "LateNotification not matched"
                );
            }
            // Mark InDoubt, record RetryEvidence, ReconcileRunning -> check RetryEvidence & Reconciled.
            let Ok(_) = apply_cmd(&mut state2, WORKER_PRODUCER, Command::MarkInDoubt { job: j1 }) else {
                return Err(TestCaseError::fail("doubt2"));
            };
            let ev_retry = RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>());
            let Ok(_) = apply_cmd(&mut state2, WORKER_PRODUCER, Command::RecordRetryEvidence { job: j1, evidence: ev_retry }) else {
                return Err(TestCaseError::fail("ev2"));
            };
            let Ok(_) = apply_cmd(&mut state2, WORKER_PRODUCER, Command::ReconcileRunning { job: j1 }) else {
                return Err(TestCaseError::fail("reconcile2"));
            };
            let rep_ev_retry = WorkerReport::<u16>::RetryEvidence { job: j1, evidence: ev_retry };
            let rep_reconciled = WorkerReport::<u16>::Reconciled { job: j1 };
            {
                let derive_fn = |job: JobId, ctxs: &ContextStore<u16>| state2.derive_effective_input(job, ctxs);
                prop_assert!(
                    is_unacknowledged_report_already_persisted_dyn(
                        state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn, &contexts, &empty_m, &empty_r,
                        &rep_ev_retry
                    ),
                    "RetryEvidence persisted"
                );
                prop_assert!(
                    is_unacknowledged_report_already_persisted_dyn(
                        state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn, &contexts, &empty_m, &empty_r,
                        &rep_reconciled
                    ),
                    "Reconciled persisted"
                );
            }
            // Succeed with PatternRef expansion -> test every Succeeded matching & mismatch branch!
            let Ok(succ_acc) = apply_cmd(
                &mut state2,
                WORKER_PRODUCER,
                Command::ReportSuccess {
                    job: j1,
                    outcome: tag,
                    output_context_id: out_ctx_id,
                    proposed_expansion: Some(inline_wf.clone()),
                },
            ) else { return Err(TestCaseError::fail("succ2")); };
            let pat_exp = ExpansionProposal::PatternRef { id: pat_id.clone(), version: Some(v1) };
            let succ_pat_rep = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec![7u16],
                expansion: Some(pat_exp.clone()),
            };
            let succ_inline_rep = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec![7u16],
                expansion: Some(ExpansionProposal::Inline(inline_wf.clone())),
            };
            let succ_none_rep = WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec![7u16],
                expansion: None,
            };
            let pat_meta = AcceptedReportMetadata {
                report_digest: Some(compute_worker_report_digest(&succ_pat_rep)),
                expansion_identity: Some(ExpansionProposalIdentity::from_proposal(Some(&pat_exp))),
                resolved_pattern: Some((pat_id.clone(), v1)),
                succeeded_outcome: Some(tag),
                job_report_cursor: None,
            };
            let mut in_mem_m = BTreeMap::new();
            drop(in_mem_m.insert(succ_acc.id(), pat_meta.clone()));
            let mut in_mem_r = BTreeMap::new();
            drop(in_mem_r.insert(succ_acc.id(), succ_none_rep.clone()));
            let derive_fn2 = |job: JobId, ctxs: &ContextStore<u16>| state2.derive_effective_input(job, ctxs);
            let derive_err = |_: JobId, _: &ContextStore<u16>| Err(KernelError::UnknownJob(j1));
            // Mismatched in_memory_reports -> false.
            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &in_mem_m, &in_mem_r,
                &succ_pat_rep
            ));
            // Matching PatternRef with resolved_pattern metadata -> true.
            prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &in_mem_m, &empty_r,
                &succ_pat_rep
            ));
            // PatternRef without resolved_pattern metadata (uses resolve_proposal) -> true (v1 matches inline_wf).
            prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &empty_m, &empty_r,
                &succ_pat_rep
            ));
            // Inline expansion without resolved_pattern metadata -> true; with resolved_pattern metadata -> false.
            prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &empty_m, &empty_r,
                &succ_inline_rep
            ));
            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &in_mem_m, &empty_r,
                &succ_inline_rep
            ));
            // None expansion against Some(persisted_wf) -> false.
            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &empty_m, &empty_r,
                &succ_none_rep
            ));
            // Mismatched job/outcome -> false.
            let succ_wrong_job = WorkerReport::<u16>::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: vec![7],
                expansion: Some(pat_exp.clone()),
            };
            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &empty_m, &empty_r,
                &succ_wrong_job
            ));
            // Mismatched metadata digest -> false.
            let bad_digest_meta = AcceptedReportMetadata {
                report_digest: Some(d_other),
                ..AcceptedReportMetadata::default()
            };
            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| Some(bad_digest_meta.clone()), &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &empty_m, &empty_r,
                &succ_pat_rep
            ));
            // derive_input error & extend error -> false.
            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_err, &contexts, &empty_m, &empty_r,
                &succ_pat_rep
            ));
            let succ_oversized = WorkerReport::<u16>::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec![1; MAX_CONTEXT_ITEMS + 1],
                expansion: Some(pat_exp),
            };
            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                state2.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_fn2, &contexts, &empty_m, &empty_r,
                &succ_oversized
            ));
            // collect_retired_jobs, last_phase_change, phase_before_fact_for_job, last_phase_transition_for_job.
            prop_assert!(collect_retired_jobs(state2.view()).contains(&j1));
            prop_assert!(last_phase_change(state2.view().event_log().accepted(), j1).is_some());
            prop_assert!(phase_before_fact_for_job(state2.view().event_log().accepted(), j1, 4).is_some());
            prop_assert_eq!(
                last_phase_transition_for_job(state2.view().event_log().accepted(), j1),
                Some((JobPhase::Running, JobPhase::Succeeded))
            );
            // Failed(Cancelled), Failed(ValidationRejected), Failed(CapabilityError), CancelAcknowledged checks.
            let rep_cancel_ack = WorkerReport::<u16>::CancelAcknowledged { job: j1, cancel_event: cancel_acc.id() };
            prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                state.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_err, &contexts, &empty_m, &empty_r,
                &rep_cancel_ack
            ));
            let Ok(_) = apply_cmd(&mut state, WORKER_PRODUCER, Command::ReportFailure { job: j1, reason: FailureKind::Cancelled }) else {
                return Err(TestCaseError::fail("cancel fail"));
            };
            let rep_failed_can = WorkerReport::<u16>::Failed { job: j1, reason: FailureKind::Cancelled };
            prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                state.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_err, &contexts, &empty_m, &empty_r,
                &rep_failed_can
            ));
            // Failed(ValidationRejected) & Failed(CapabilityError) branches.
            let mut state3 = ExecutionState::new();
            let Ok(_) = apply_cmd(&mut state3, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                session: s1, workflow: wf.clone(), initial_context_id: init_ctx, entry_outcome: tag, run_salt: None,
            }) else { return Err(TestCaseError::fail("s3")); };
            let Some(r3) = state3.view().ready_atomic_transitions().into_iter().next() else {
                return Err(TestCaseError::fail("r3"));
            };
            let Ok(_) = apply_cmd(&mut state3, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                scope: r3.scope, job: j1, transition: r3.transition, selected_indices: r3.selected_indices,
            }) else { return Err(TestCaseError::fail("c3")); };
            let Ok(_) = apply_cmd(&mut state3, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
            }) else { return Err(TestCaseError::fail("sub3")); };
            let Ok(_) = apply_cmd(&mut state3, WORKER_PRODUCER, Command::MarkRunning { job: j1 }) else {
                return Err(TestCaseError::fail("run3"));
            };
            let Ok(val_fail_acc) = apply_cmd(&mut state3, WORKER_PRODUCER, Command::ReportFailure {
                job: j1, reason: FailureKind::ValidationRejected,
            }) else { return Err(TestCaseError::fail("vf3")); };
            let val_fail_rep = WorkerReport::<u16>::Failed { job: j1, reason: FailureKind::ValidationRejected };
            let val_meta = AcceptedReportMetadata {
                report_digest: Some(compute_worker_report_digest(&val_fail_rep)),
                ..AcceptedReportMetadata::default()
            };
            let mut m3 = BTreeMap::new();
            drop(m3.insert(val_fail_acc.id(), val_meta));
            prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                state3.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_err, &contexts, &m3, &empty_r,
                &val_fail_rep
            ));
            let mut r3_map = BTreeMap::new();
            drop(r3_map.insert(val_fail_acc.id(), succ_none_rep.clone()));
            prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                state3.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_err, &contexts, &empty_m, &r3_map,
                &succ_none_rep
            ));
            let rep_fail_cap = WorkerReport::<u16>::Failed { job: j1, reason: FailureKind::CapabilityError };
            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                state3.view(), &|_| None, &resolve_prop, &resolve_exact, &derive_err, &contexts, &empty_m, &empty_r,
                &rep_fail_cap
            ));

            // 5. is_capped_late_notification & is_capped_retry_evidence & is_capped_droppable_report.
            let rep_late_j2 = WorkerReport::<u16>::LateNotification { job: j2, detail: "x".to_owned() };
            let rep_ev_j2 = WorkerReport::<u16>::RetryEvidence { job: j2, evidence: ev_retry };
            prop_assert!(!is_capped_late_notification(state.view(), &rep_started));
            prop_assert!(!is_capped_late_notification(state.view(), &rep_late_j2));
            prop_assert!(!is_capped_retry_evidence(state.view(), &rep_started));
            prop_assert!(!is_capped_retry_evidence(state.view(), &rep_ev_j2));
            prop_assert!(!is_capped_retry_evidence(state.view(), &rep_ev_retry));
            // Fill late notifications to cap on terminal Cancelled job j1.
            for _ in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                drop(apply_cmd(&mut state, WORKER_PRODUCER, Command::RecordLateNotification { job: j1, detail: "d".to_owned() }));
            }
            let late_rep = WorkerReport::<u16>::LateNotification { job: j1, detail: "overflow".to_owned() };
            prop_assert!(is_capped_droppable_report(state.view(), &late_rep));
            // Also test reconcile_persisted_unacknowledged_report on FullScriptedStore with ALL outcomes + error!
            let mut ps_rec = PersistedState::new(FullScriptedStore::default());
            for acc in state.view().event_log().accepted() {
                let _ = ps_rec.store_mut().persist_accepted(acc);
            }
            if let Ok(mut ps_replayed) = PersistedState::recover(
                FullScriptedStore { inner: ps_rec.store().inner.clone(), ..FullScriptedStore::default() },
                &contexts,
            ) {
                let mut w_cap = FullScriptedWorker::<u16>::default();
                // None outcome (no unacked report).
                prop_assert!(matches!(
                    reconcile_persisted_unacknowledged_report(
                        &mut ps_replayed, &cat, &contexts, &empty_m, &empty_r, &VecDeque::new(), &mut w_cap
                    ),
                    Ok(UnackedReconcileOutcome::None)
                ));
                w_cap.unacked = Some((late_rep.clone(), Some(seq2)));
                let mut pend_q = VecDeque::new();
                pend_q.push_back(PendingWorkerReport::new(WorkerReport::Started { job: j1 }, Some(seq1), ReportOrigin::Held));
                // Behind pending -> RetainedUnresolved.
                let behind_res = reconcile_persisted_unacknowledged_report(
                    &mut ps_replayed, &cat, &contexts, &empty_m, &empty_r, &pend_q, &mut w_cap
                );
                prop_assert!(matches!(behind_res, Ok(UnackedReconcileOutcome::RetainedUnresolved(_))));
                // Empty pending with fail_cursor=true -> Err at reconcile.rs:923!
                ps_replayed.store_mut().fail_cursor = true;
                let err_res = reconcile_persisted_unacknowledged_report(
                    &mut ps_replayed, &cat, &contexts, &empty_m, &empty_r, &VecDeque::new(), &mut w_cap
                );
                prop_assert!(err_res.is_err());
                ps_replayed.store_mut().fail_cursor = false;
                // Empty pending -> DroppedCapped.
                let drop_res = reconcile_persisted_unacknowledged_report(
                    &mut ps_replayed, &cat, &contexts, &empty_m, &empty_r, &VecDeque::new(), &mut w_cap
                );
                prop_assert!(matches!(drop_res, Ok(UnackedReconcileOutcome::DroppedCapped(j)) if j == j1));
                // Sequenced already-persisted -> AcknowledgedPersisted.
                w_cap.unacked = Some((WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled }, None));
                let ack_res = reconcile_persisted_unacknowledged_report(
                    &mut ps_replayed, &cat, &contexts, &empty_m, &empty_r, &VecDeque::new(), &mut w_cap
                );
                prop_assert!(matches!(ack_res, Ok(UnackedReconcileOutcome::AcknowledgedPersisted(j)) if j == j1));
                // WaitsInQueue -> LeaveHeld -> None.
                let mut w_wait = FullScriptedWorker::<u16> {
                    unacked: Some((WorkerReport::InDoubt { job: j1 }, None)),
                    ..FullScriptedWorker::default()
                };
                let mut wait_q = VecDeque::new();
                wait_q.push_back(PendingWorkerReport::new(WorkerReport::InDoubt { job: j1 }, None, ReportOrigin::Held));
                let wait_res = reconcile_persisted_unacknowledged_report(
                    &mut ps_replayed, &cat, &contexts, &empty_m, &empty_r, &wait_q, &mut w_wait
                );
                prop_assert!(matches!(wait_res, Ok(UnackedReconcileOutcome::None)));
                // InDoubt not in queue -> exercises in_doubt_held_report path.
                let doubt_res = reconcile_persisted_unacknowledged_report(
                    &mut ps_replayed, &cat, &contexts, &empty_m, &empty_r, &VecDeque::new(), &mut w_wait
                );
                prop_assert!(doubt_res.is_ok());
            }
            drop((other_pat_id, ev2));
        }

        #[test]
        fn tick_lifecycle_splices_composites_cancels_caps_and_fault_recovery_invariants(
            cap_val in 1u16..=16,
        ) {
            let tag = GuardTag::const_new::<1>();
            let s1 = SessionId::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let seq1 = JobReportSeq::const_new::<1>();
            let seq2 = JobReportSeq::const_new::<2>();
            let Ok(wf) = sequence(vec![CapabilityId::const_new::<1>()]) else {
                return Err(TestCaseError::fail("wf"));
            };
            let Ok(inline_wf) = sequence(vec![CapabilityId::const_new::<2>()]) else {
                return Err(TestCaseError::fail("inline_wf"));
            };

            // A. Paused tick, dispatch failure flush, pending report block & event_id reuse on retry,
            //    DuplicateEvent clearing pending.event_id, AcceptedJobSucceeded RecordTooLarge fallback,
            //    RefusalWithoutRoom (Log) and MAX_STORED_REFUSALS_PER_JOB (Job) dropping refusals,
            //    and RecordedProducer artifact storage (ok & error).
            let mut coord = Coordinator::with_context_sink_and_artifact_store(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
                FailingArtifactStore::default(),
            );
            prop_assert!(coord.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            // Paused steering -> tick delegates to tick_drain_only (materializes CreateJob, doesn't submit).
            prop_assert!(coord.pause_admissions().is_ok());
            prop_assert!(matches!(coord.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob
            prop_assert!(matches!(coord.tick(), Ok(TickOutcome::Blocked(_)))); // Drain-only does not submit
            prop_assert!(coord.resume_admissions().is_ok());

            // RecordedProducer artifact store failure propagates RuntimeError::Artifact.
            coord.worker_mut().recorded_prov = true;
            coord.artifacts.fail_put = true;
            prop_assert!(matches!(coord.tick(), Err(RuntimeError::Artifact(_))));
            coord.artifacts.fail_put = false;

            // Rejected worker dispatch records pending_dispatch_failure, blocks direct commands, then flushes on next tick.
            coord.worker_mut().reject_dispatch_once = true;
            prop_assert!(matches!(coord.tick(), Err(RuntimeError::Worker(_))));
            prop_assert_eq!(coord.pause_admissions(), Err(RuntimeError::PendingDispatchFailure(j1)));
            prop_assert!(matches!(coord.tick(), Ok(TickOutcome::Progressed(_)))); // Flushes CapabilityError failure!

            // B. Retry / InDoubt / RetryEvidence cap / CancelObserved deadline / CancelTerminalOverdue /
            //    Cancelled session draining (Created + Running) / worker_mut sync branches.
            let mut c2 = Coordinator::with_context_sink(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
            )
            .with_artifact_store(FailingArtifactStore::default());
            prop_assert!(c2.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            c2.worker_mut().now_ms = Some(EpochMillis::from_millis(1000));
            c2.worker_mut().deadline_ms = Some(EpochMillis::from_millis(2000));
            prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
            prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1
            // Transient store error on Started report leaves it in pending_reports -> blocks direct command & reuses event_id on retry.
            c2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, Some(seq1)));
            c2.store_mut().fail_accept_once = Some(StoreError::Io {
                op: StoreIoOp::WriteFile,
                kind: StoreIoErrorKind::Interrupted,
            });
            prop_assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
            prop_assert_eq!(c2.pause_admissions(), Err(RuntimeError::PendingWorkerReport(j1)));
            // DuplicateEvent clears pending.event_id cleanly.
            c2.store_mut().fail_duplicate_next = true;
            prop_assert!(matches!(c2.tick(), Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))));
            // Retry succeeds cleanly.
            prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Progressed(_))));
            // Mark InDoubt, saturate RetryEvidence cap, verify capped RetryEvidence is dropped cleanly.
            c2.worker_mut().reports.push_back((WorkerReport::InDoubt { job: j1 }, None));
            prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Progressed(_))));
            for w_idx in 1..=(MAX_RETRY_EVIDENCE_PER_JOB as u64) {
                if let Some(wid) = RetryWitnessId::try_from_u64(w_idx) {
                    c2.worker_mut().reports.push_back((
                        WorkerReport::RetryEvidence {
                            job: j1,
                            evidence: RetrySafetyEvidence::explicit_policy(wid),
                        },
                        None,
                    ));
                    prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Progressed(_))));
                }
            }
            let capped_ev = WorkerReport::RetryEvidence {
                job: j1,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<999>()),
            };
            prop_assert!(is_capped_retry_evidence(c2.view(), &capped_ev));
            c2.worker_mut().reports.push_back((capped_ev, None));
            prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Blocked(_))));

            // Reconcile back to Running, request cancel + ack cancel -> advance clock past bounding_deadline -> TimedOut!
            c2.worker_mut().reports.push_back((WorkerReport::Reconciled { job: j1 }, None));
            prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Progressed(_))));
            let Ok(cancel_ev) = c2.request_cancel(j1) else {
                return Err(TestCaseError::fail("request_cancel"));
            };
            c2.worker_mut().reports.push_back((
                WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev.id() },
                None,
            ));
            prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Progressed(_))));
            // Advance clock past bounding deadline 2000 -> reconcile_expired_cancel_observed_job emits JobFailed(TimedOut).
            c2.worker_mut().now_ms = Some(EpochMillis::from_millis(2500));
            prop_assert!(matches!(c2.tick(), Ok(TickOutcome::Progressed(_))));
            // Now test RefusalWithoutRoom(Log) and per-job refusal limit (MAX_STORED_REFUSALS_PER_JOB).
            c2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
            c2.store_mut().fail_reject_once = Some(StoreError::CapacityExceeded {
                resource: StoreCapacityResource::RejectedEvents,
                limit: 1,
            });
            let log_drop = c2.tick();
            prop_assert!(
                matches!(
                    log_drop,
                    Ok(TickOutcome::ReportDropped {
                        cause: ReportDropCause::RefusalNotStored { limit: RefusalLimit::Log, .. },
                        ..
                    })
                ),
                "expected Log RefusalNotStored drop"
            );
            for _ in 0..MAX_STORED_REFUSALS_PER_JOB {
                c2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                let r_tick = c2.tick();
                prop_assert!(matches!(r_tick, Ok(TickOutcome::ReportRefused { .. })), "expected ReportRefused");
            }
            c2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
            let job_drop = c2.tick();
            prop_assert!(
                matches!(
                    job_drop,
                    Ok(TickOutcome::ReportDropped {
                        cause: ReportDropCause::RefusalNotStored { limit: RefusalLimit::Job, .. },
                        ..
                    })
                ),
                "expected Job RefusalNotStored drop"
            );

            // C. AcceptedJobSucceeded RecordTooLarge fallback -> ValidationRejected,
            //    plus SpliceAdmitted & SpliceRejected.
            let mut c3 = Coordinator::with_context_sink(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
            )
            .with_artifact_store(FailingArtifactStore::default());
            prop_assert!(c3.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            prop_assert!(matches!(c3.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob
            prop_assert!(matches!(c3.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob
            c3.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, Some(seq1)));
            prop_assert!(matches!(c3.tick(), Ok(TickOutcome::Progressed(_))));
            c3.worker_mut().reports.push_back((
                WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec![cap_val],
                    expansion: None,
                },
                Some(seq2),
            ));
            c3.store_mut().fail_accept_once = Some(StoreError::RecordTooLarge { actual: 9999, limit: 100 });
            let fallback_res = c3.tick();
            prop_assert!(
                matches!(
                    fallback_res,
                    Ok(TickOutcome::Progressed(ref acc))
                        if matches!(acc.payload(), Fact::JobFailed { reason: FailureKind::ValidationRejected, .. })
                ),
                "expected ValidationRejected fallback"
            );
            // Also verify submit_and_dispatch with UnknownJob.
            prop_assert_eq!(
                c3.submit_and_dispatch(JobId::const_new::<99>()),
                Err(RuntimeError::Kernel(KernelError::UnknownJob(JobId::const_new::<99>())))
            );
            // Also verify composite_rejection_reason_for_store_error across all error kinds.
            prop_assert_eq!(
                Coordinator::<u16, FullScriptedStore, InMemoryPatternCatalog<CapabilityId, GuardTag>, FullScriptedWorker<u16>, DeterministicEnv, CausalFifoRanker, FaultContextSink<u16>>::composite_rejection_reason_for_store_error(
                    &StoreError::RecordTooLarge { actual: 10, limit: 5 }
                ),
                Some(CompositeEntryRejectionReason::RecordTooLarge)
            );
            prop_assert_eq!(
                Coordinator::<u16, FullScriptedStore, InMemoryPatternCatalog<CapabilityId, GuardTag>, FullScriptedWorker<u16>, DeterministicEnv, CausalFifoRanker, FaultContextSink<u16>>::composite_rejection_reason_for_store_error(
                    &StoreError::InvalidRecord(InvalidRecordReason::SuccessMetadataOnOtherFact)
                ),
                Some(CompositeEntryRejectionReason::InvalidRecord)
            );
            prop_assert_eq!(
                Coordinator::<u16, FullScriptedStore, InMemoryPatternCatalog<CapabilityId, GuardTag>, FullScriptedWorker<u16>, DeterministicEnv, CausalFifoRanker, FaultContextSink<u16>>::composite_rejection_reason_for_store_error(
                    &StoreError::LockHeld
                ),
                None
            );

            // D. Splice admission + Composite enter/exit + Composite rejection on RecordTooLarge / InvalidRecord / LockHeld / LimitExceeded.
            if let Some(comp_wf) = build_simple_composite_wf() {
                // Happy path composite enter + child job + exit.
                let mut cc = Coordinator::with_context_sink(
                    FullScriptedStore::default(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    FullScriptedWorker::<u16>::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                    FaultContextSink::<u16>::default(),
                )
                .with_artifact_store(FailingArtifactStore::default());
                prop_assert!(cc.start_session(s1, comp_wf.clone(), Context::empty(), tag).is_ok());
                // EnterComposite
                prop_assert!(matches!(cc.tick(), Ok(TickOutcome::Progressed(_))));
                // CreateJob (child) + SubmitJob
                prop_assert!(matches!(cc.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(cc.tick(), Ok(TickOutcome::Progressed(_))));
                cc.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                cc.worker_mut().reports.push_back((
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![1],
                        expansion: Some(ExpansionProposal::Inline(inline_wf.clone())),
                    },
                    None,
                ));
                prop_assert!(matches!(cc.tick(), Ok(TickOutcome::Progressed(_)))); // Started
                prop_assert!(matches!(cc.tick(), Ok(TickOutcome::Progressed(_)))); // Succeeded with Inline expansion
                // Next tick admits or rejects splice!
                prop_assert!(matches!(cc.tick(), Ok(TickOutcome::Progressed(_))));
                // Run ticks until ExitComposite / Completed.
                for _ in 0..8 {
                    let out = cc.tick();
                    if matches!(out, Ok(TickOutcome::Completed(_) | TickOutcome::Blocked(_) | TickOutcome::Idle)) {
                        break;
                    }
                }

                // Composite entry store failure -> RecordTooLarge fallback RejectCompositeEntry.
                let mut cc_err = Coordinator::with_context_sink(
                    FullScriptedStore::default(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    FullScriptedWorker::<u16>::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                    FaultContextSink::<u16>::default(),
                )
                .with_artifact_store(FailingArtifactStore::default());
                prop_assert!(cc_err.start_session(s1, comp_wf.clone(), Context::empty(), tag).is_ok());
                // Sink transient error propagates.
                cc_err.context_sink.fail_persist = Some(StoreError::LockHeld);
                // Interning empty context is already cached, so test store error on EnterComposite directly!
                cc_err.context_sink.fail_persist = None;
                cc_err.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                prop_assert_eq!(cc_err.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                // Permanent RecordTooLarge on EnterComposite -> RejectCompositeEntry(RecordTooLarge).
                cc_err.store_mut().fail_accept_once = Some(StoreError::RecordTooLarge { actual: 999, limit: 10 });
                prop_assert!(matches!(cc_err.tick(), Ok(TickOutcome::Progressed(_))));
            }

            // Composite entry LimitExceeded & sink RecordTooLarge / InvalidRecord / LockHeld.
            let half_a: Vec<u16> = (0u16..130u16).collect();
            let half_b: Vec<u16> = (1000u16..1130u16).collect();
            if let Some(two_comp_wf) = build_two_input_composite_wf() {
                let mut c_lim = Coordinator::with_context_sink(
                    FullScriptedStore::default(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    FullScriptedWorker::<u16>::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                    FaultContextSink::<u16>::default(),
                )
                .with_artifact_store(FailingArtifactStore::default());
                prop_assert!(c_lim.start_session(s1, two_comp_wf.clone(), Context::empty(), tag).is_ok());
                // j1 (t_split) -> empty
                prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_))));
                c_lim.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                c_lim.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                    None,
                ));
                prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_))));
                // j2 (t_a) -> half_a (130 distinct items), j3 (t_b) -> half_b (130 distinct items)
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j2
                prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j3
                prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j2
                prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j3
                c_lim.worker_mut().reports.push_back((WorkerReport::Started { job: j2 }, None));
                c_lim.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j2, outcome: tag, context_delta: half_a.clone(), expansion: None },
                    None,
                ));
                c_lim.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                c_lim.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j3, outcome: tag, context_delta: half_b.clone(), expansion: None },
                    None,
                ));
                for _ in 0..4 {
                    prop_assert!(matches!(c_lim.tick(), Ok(TickOutcome::Progressed(_))));
                }
                // Joining 130 + 130 = 260 distinct items > MAX_CONTEXT_ITEMS (256) -> RejectCompositeEntry(ContextLimitExceeded)!
                let lim_comp_tick = c_lim.tick();
                prop_assert!(
                    matches!(
                        lim_comp_tick,
                        Ok(TickOutcome::Progressed(ref a))
                            if matches!(
                                a.payload(),
                                Fact::CompositeEntryRejected {
                                    reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                                    ..
                                }
                            )
                    ),
                    "expected CompositeEntryRejected(ContextLimitExceeded)"
                );

                // Also test sink LockHeld & RecordTooLarge on composite entry join context interning.
                let mut c_sink = Coordinator::with_context_sink(
                    FullScriptedStore::default(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    FullScriptedWorker::<u16>::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                    FaultContextSink::<u16>::default(),
                )
                .with_artifact_store(FailingArtifactStore::default());
                prop_assert!(c_sink.start_session(s1, two_comp_wf, Context::empty(), tag).is_ok());
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                c_sink.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                c_sink.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                    None,
                ));
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                c_sink.worker_mut().reports.push_back((WorkerReport::Started { job: j2 }, None));
                c_sink.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j2, outcome: tag, context_delta: vec![3], expansion: None },
                    None,
                ));
                c_sink.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                c_sink.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j3, outcome: tag, context_delta: vec![4], expansion: None },
                    None,
                ));
                for _ in 0..4 {
                    prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
                }
                // Joining [3] + [4] creates brand-new context [3, 4], hitting context_sink.persist_context!
                c_sink.context_sink.fail_persist = Some(StoreError::LockHeld);
                prop_assert_eq!(c_sink.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                c_sink.context_sink.fail_persist = Some(StoreError::RecordTooLarge { actual: 99, limit: 10 });
                prop_assert!(matches!(c_sink.tick(), Ok(TickOutcome::Progressed(_))));
            }

            // E. Cancelled session draining (both Created job and Running uncancelled job) + orphan CancelObserved recovery.
            let mut c_can = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
            );
            let s2 = SessionId::const_new::<2>();
            let Ok(ctx_s2) = Context::try_new(vec![99u16]) else {
                return Err(TestCaseError::fail("ctx_s2"));
            };
            prop_assert!(c_can.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            prop_assert!(c_can.start_session(s2, wf.clone(), ctx_s2.clone(), tag).is_ok());
            // Materialize CreateJob for s1 (j1) and s2 (j2), submit j1 only.
            prop_assert!(matches!(c_can.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
            prop_assert!(matches!(c_can.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j2
            prop_assert!(matches!(c_can.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1
            c_can.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
            prop_assert!(matches!(c_can.tick(), Ok(TickOutcome::Progressed(_)))); // Running j1
            // Cancel both sessions -> tick drains j1 (RequestCancel) and j2 (ReportFailure(Cancelled)).
            prop_assert!(c_can.cancel_session(s1).is_ok());
            prop_assert!(c_can.cancel_session(s2).is_ok());
            prop_assert!(matches!(c_can.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(matches!(c_can.tick(), Ok(TickOutcome::Progressed(_))));

            // Orphan CancelObserved recovery -> next_unowned_recovered_job cancels job!
            if let Some(cancel_ev_id) = c_can.view().cancel_requested_event(j1) {
                c_can.worker_mut().reports.push_back((
                    WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev_id },
                    None,
                ));
                prop_assert!(matches!(c_can.tick(), Ok(TickOutcome::Progressed(_))));
                if let Ok(mut c_rec) = Coordinator::recover(
                    c_can.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    FullScriptedWorker::<u16>::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    c_can.contexts().clone(),
                ) {
                    // Fresh worker does not own j1 (CancelObserved) -> tick emits Fact::JobCancelled!
                    prop_assert!(matches!(c_rec.tick(), Ok(TickOutcome::Progressed(_))));
                }
            }

            // F. Two-input atomic workflow: submit_and_dispatch LimitExceeded -> ValidationRejected,
            //    plus LargeItem ByteLimitExceeded on composite entry!
            if let Some(two_atom) = build_two_input_atomic_wf() {
                let mut c_lim_a = Coordinator::with_context_sink(
                    FullScriptedStore::default(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    FullScriptedWorker::<u16>::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                    FaultContextSink::<u16>::default(),
                )
                .with_artifact_store(FailingArtifactStore::default());
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                prop_assert!(c_lim_a.start_session(s1, two_atom, Context::empty(), tag).is_ok());
                prop_assert!(matches!(c_lim_a.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
                prop_assert!(matches!(c_lim_a.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1
                c_lim_a.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                c_lim_a.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                    None,
                ));
                prop_assert!(matches!(c_lim_a.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_lim_a.tick(), Ok(TickOutcome::Progressed(_))));
                for _ in 0..4 {
                    prop_assert!(matches!(c_lim_a.tick(), Ok(TickOutcome::Progressed(_))));
                }
                c_lim_a.worker_mut().reports.push_back((WorkerReport::Started { job: j2 }, None));
                c_lim_a.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j2, outcome: tag, context_delta: half_a.clone(), expansion: None },
                    None,
                ));
                c_lim_a.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                c_lim_a.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j3, outcome: tag, context_delta: half_b.clone(), expansion: None },
                    None,
                ));
                for _ in 0..4 {
                    prop_assert!(matches!(c_lim_a.tick(), Ok(TickOutcome::Progressed(_))));
                }
                prop_assert!(matches!(c_lim_a.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j4
                // SubmitJob j4 derives effective input (130 + 130 distinct > 256) -> LimitExceeded -> ValidationRejected!
                let lim_a_tick = c_lim_a.tick();
                prop_assert!(
                    matches!(
                        lim_a_tick,
                        Ok(TickOutcome::Progressed(ref a))
                            if matches!(a.payload(), Fact::JobFailed { reason: FailureKind::ValidationRejected, .. })
                    ),
                    "expected ValidationRejected on submit_and_dispatch LimitExceeded"
                );
            }

            // ByteLimitExceeded & full enter_ready_composite closure on LargeItem (one single monomorphization).
            if let Some(two_comp_wf) = build_two_input_composite_wf() {
                let mk_large = || {
                    Coordinator::with_context_sink_and_artifact_store(
                        FullScriptedStore::default(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        FullScriptedWorker::<LargeItem>::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::<LargeItem>::new(),
                        FaultContextSink::<LargeItem>::default(),
                        FailingArtifactStore::default(),
                    )
                };
                let mut c_byte = mk_large();
                let big_a = LargeItem(vec![0xAA; symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 64]);
                let big_b = LargeItem(vec![0xBB; symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 64]);
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                prop_assert!(c_byte.start_session(s1, two_comp_wf.clone(), Context::empty(), tag).is_ok());
                prop_assert!(matches!(c_byte.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_byte.tick(), Ok(TickOutcome::Progressed(_))));
                c_byte.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                c_byte.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                    None,
                ));
                prop_assert!(matches!(c_byte.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_byte.tick(), Ok(TickOutcome::Progressed(_))));
                for _ in 0..4 {
                    prop_assert!(matches!(c_byte.tick(), Ok(TickOutcome::Progressed(_))));
                }
                c_byte.worker_mut().reports.push_back((WorkerReport::Started { job: j2 }, None));
                c_byte.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j2, outcome: tag, context_delta: vec![big_a], expansion: None },
                    None,
                ));
                c_byte.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                c_byte.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j3, outcome: tag, context_delta: vec![big_b], expansion: None },
                    None,
                ));
                for _ in 0..4 {
                    prop_assert!(matches!(c_byte.tick(), Ok(TickOutcome::Progressed(_))));
                }
                // Joining two distinct >half-MAX_CONTEXT_TOTAL_BYTES items -> ByteLimitExceeded -> RejectCompositeEntry(RecordTooLarge)!
                let byte_comp_tick = c_byte.tick();
                prop_assert!(
                    matches!(
                        byte_comp_tick,
                        Ok(TickOutcome::Progressed(ref a))
                            if matches!(
                                a.payload(),
                                Fact::CompositeEntryRejected {
                                    reason: CompositeEntryRejectionReason::RecordTooLarge,
                                    ..
                                }
                            )
                    ),
                    "expected CompositeEntryRejected(RecordTooLarge)"
                );
                // Cover every remaining arm of enter_ready_composite on this exact LargeItem monomorphization:
                let mut c_lg_lim = mk_large();
                prop_assert!(c_lg_lim.start_session(s1, two_comp_wf.clone(), Context::empty(), tag).is_ok());
                for _ in 0..2 {
                    prop_assert!(matches!(c_lg_lim.tick(), Ok(TickOutcome::Progressed(_))));
                }
                c_lg_lim.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                c_lg_lim.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                    None,
                ));
                for _ in 0..6 {
                    prop_assert!(matches!(c_lg_lim.tick(), Ok(TickOutcome::Progressed(_))));
                }
                let half_a: Vec<LargeItem> = (0u8..130).map(|b| LargeItem(vec![0, b])).collect();
                let half_b: Vec<LargeItem> = (0u8..130).map(|b| LargeItem(vec![1, b])).collect();
                c_lg_lim.worker_mut().reports.push_back((WorkerReport::Started { job: j2 }, None));
                c_lg_lim.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j2, outcome: tag, context_delta: half_a, expansion: None },
                    None,
                ));
                c_lg_lim.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                c_lg_lim.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j3, outcome: tag, context_delta: half_b, expansion: None },
                    None,
                ));
                for _ in 0..4 {
                    prop_assert!(matches!(c_lg_lim.tick(), Ok(TickOutcome::Progressed(_))));
                }
                prop_assert!(matches!(c_lg_lim.tick(), Ok(TickOutcome::Progressed(_)))); // ContextLimitExceeded
                let mut c_lg_2 = mk_large();
                prop_assert!(c_lg_2.start_session(s1, two_comp_wf, Context::empty(), tag).is_ok());
                for _ in 0..2 {
                    prop_assert!(matches!(c_lg_2.tick(), Ok(TickOutcome::Progressed(_))));
                }
                c_lg_2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                c_lg_2.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                    None,
                ));
                for _ in 0..6 {
                    prop_assert!(matches!(c_lg_2.tick(), Ok(TickOutcome::Progressed(_))));
                }
                c_lg_2.worker_mut().reports.push_back((WorkerReport::Started { job: j2 }, None));
                c_lg_2.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j2, outcome: tag, context_delta: vec![LargeItem(vec![1])], expansion: None },
                    None,
                ));
                c_lg_2.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                c_lg_2.worker_mut().reports.push_back((
                    WorkerReport::Succeeded { job: j3, outcome: tag, context_delta: vec![LargeItem(vec![2])], expansion: None },
                    None,
                ));
                for _ in 0..4 {
                    prop_assert!(matches!(c_lg_2.tick(), Ok(TickOutcome::Progressed(_))));
                }
                c_lg_2.context_sink.fail_persist = Some(StoreError::LockHeld);
                prop_assert_eq!(c_lg_2.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                c_lg_2.context_sink.fail_persist = None;
                let saved_lg_ctxs = c_lg_2.contexts.clone();
                if let Ok(frz_lg) = ContextStore::from_entries_with_next_id(saved_lg_ctxs.entries(), None) {
                    c_lg_2.contexts = frz_lg;
                    prop_assert_eq!(
                        c_lg_2.tick(),
                        Err(RuntimeError::Context(symbiote_context::ContextError::LimitExceeded))
                    );
                }
                let mut init_only_lg = ContextStore::<LargeItem>::new();
                let _ = init_only_lg.intern(Context::empty());
                c_lg_2.contexts = init_only_lg;
                prop_assert!(matches!(c_lg_2.tick(), Err(RuntimeError::Kernel(_))));
                c_lg_2.contexts = saved_lg_ctxs;
                c_lg_2.context_sink.fail_persist = Some(StoreError::RecordTooLarge { actual: 99, limit: 1 });
                prop_assert!(matches!(c_lg_2.tick(), Ok(TickOutcome::Progressed(_))));
                if let Some(simple_cw) = build_simple_composite_wf() {
                    let mut c_lg_cap = mk_large();
                    c_lg_cap.persisted = PersistedState::with_max_events(
                        FullScriptedStore::default(),
                        EventCapacity::const_new::<1>(),
                    );
                    prop_assert!(c_lg_cap.start_session(s1, simple_cw.clone(), Context::empty(), tag).is_ok());
                    prop_assert_eq!(c_lg_cap.tick(), Err(RuntimeError::EventLogCapacityExceeded));

                    let mut c_lg_env = mk_large();
                    prop_assert!(c_lg_env.start_session(s1, simple_cw.clone(), Context::empty(), tag).is_ok());
                    let saved_le = c_lg_env.env.clone();
                    let mut exh_ls = DeterministicEnv::with_initial_ids(
                        JobId::const_new::<1>(),
                        ScopeInstanceId::const_new::<9_223_372_036_854_775_807>(),
                        RevisionId::const_new::<2>(),
                    );
                    let _ = exh_ls.next_scope_id();
                    c_lg_env.env = exh_ls;
                    prop_assert_eq!(c_lg_env.tick(), Err(RuntimeError::Env(EnvError::ScopeIdExhausted)));
                    let mut exh_lev = saved_le.clone();
                    exh_lev.set_producer_next_seq(super::super::COORDINATOR_PRODUCER, LocalSeq::const_new::<9_223_372_036_854_775_807>());
                    let _ = exh_lev.next_event_id(super::super::COORDINATOR_PRODUCER);
                    c_lg_env.env = exh_lev;
                    prop_assert!(c_lg_env.tick().is_err());
                    c_lg_env.env = saved_le.clone();
                    c_lg_env.env.set_producer_next_seq(super::super::COORDINATOR_PRODUCER, LocalSeq::const_new::<1>());
                    prop_assert!(c_lg_env.tick().is_err());
                    c_lg_env.env = saved_le;
                    c_lg_env.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                    prop_assert_eq!(c_lg_env.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                    c_lg_env.persisted.store_mut().fail_accept_always = Some(StoreError::InvalidRecord(InvalidRecordReason::MetadataOnNonWorkerFact));
                    prop_assert!(c_lg_env.tick().is_err());
                    c_lg_env.persisted.store_mut().fail_accept_always = None;
                    c_lg_env.persisted.store_mut().fail_accept_once = Some(StoreError::InvalidRecord(InvalidRecordReason::MetadataOnNonWorkerFact));
                    prop_assert!(matches!(c_lg_env.tick(), Ok(TickOutcome::Progressed(_))));

                    let mut c_lg_ok = mk_large();
                    prop_assert!(c_lg_ok.start_session(s1, simple_cw, Context::empty(), tag).is_ok());
                    prop_assert!(matches!(c_lg_ok.tick(), Ok(TickOutcome::Progressed(_))));
                }
            }

            // G. Capped late-notification flood yielding to structural work when Idle.
            let mut c_flood = Coordinator::with_context_sink_and_artifact_store(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
                FailingArtifactStore::default(),
            );
            prop_assert!(c_flood.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            prop_assert!(matches!(c_flood.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(matches!(c_flood.tick(), Ok(TickOutcome::Progressed(_))));
            c_flood.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
            c_flood.worker_mut().reports.push_back((
                WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError },
                None,
            ));
            prop_assert!(matches!(c_flood.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(matches!(c_flood.tick(), Ok(TickOutcome::Progressed(_))));
            // Fill late notifications to cap on j1, then start s2 (which has ready structural work), then flood MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK!
            for _ in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                c_flood.worker_mut().reports.push_back((
                    WorkerReport::LateNotification { job: j1, detail: "fill".to_owned() },
                    None,
                ));
                prop_assert!(matches!(c_flood.tick(), Ok(TickOutcome::Progressed(_))));
            }
            prop_assert!(c_flood.start_session(s2, wf.clone(), ctx_s2, tag).is_ok());
            for _ in 0..=MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                c_flood.worker_mut().reports.push_back((
                    WorkerReport::LateNotification { job: j1, detail: "flood".to_owned() },
                    None,
                ));
            }
            // Flood hits cap and yields to ready structural work (CreateJob for s2)!
            prop_assert!(matches!(c_flood.tick(), Ok(TickOutcome::Progressed(_))));

            // H. EventLogCapacityExceeded on direct command & apply_coordinator_command Refused.
            let mut c_cap = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
            );
            c_cap.persisted = PersistedState::with_max_events(
                InMemoryEventLogStore::new(),
                EventCapacity::const_new::<1>(),
            );
            // Unstarted pause_admissions -> Refused, which consumes capacity or returns Refused!
            let ref_res = c_cap.pause_admissions();
            prop_assert!(matches!(ref_res, Err(RuntimeError::Refused { .. })), "expected Refused");

            // I. Monomorphized translate_worker_report across ALL variants via FullScriptedStore + FaultContextSink.
            let cat = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
            let mut tr_ctxs = c3.contexts().clone();
            let mut tr_sink = FaultContextSink::<u16>::default();
            if let Ok(cancel_eid) = EventId::try_new(1, 1) {
                for rep in [
                    WorkerReport::Started { job: j1 },
                    WorkerReport::InDoubt { job: j1 },
                    WorkerReport::Reconciled { job: j1 },
                    WorkerReport::RetryEvidence {
                        job: j1,
                        evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>()),
                    },
                    WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_eid },
                    WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
                    WorkerReport::LateNotification { job: j1, detail: "d".to_owned() },
                    WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                ] {
                    prop_assert!(
                        translate_worker_report(&c3.persisted, &cat, &mut tr_ctxs, &mut tr_sink, &rep)
                            .is_ok()
                    );
                }
            }

            // J. Exhaust remaining surgical branches across commands.rs, coordinator.rs, persisted.rs,
            //    reconcile.rs, report_translate.rs, and tick.rs using consistent monomorphized types.
            // 1. FailingEnv on PendingWorkerReport::ensure_event_id (coordinator.rs:95).
            {
                struct FailingEnv;
                impl RuntimeEnv for FailingEnv {
                    fn next_event_id(
                        &mut self,
                        _producer: symbiote_event_log::ProducerId,
                    ) -> Result<EventId, crate::EnvError> {
                        Err(crate::EnvError::EventSeqExhausted(WORKER_PRODUCER))
                    }
                    fn next_job_id(&mut self) -> Result<JobId, crate::EnvError> {
                        Err(crate::EnvError::JobIdExhausted)
                    }
                    fn next_scope_id(&mut self) -> Result<symbiote_kernel::ScopeInstanceId, crate::EnvError> {
                        Err(crate::EnvError::ScopeIdExhausted)
                    }
                    fn next_revision_id(&mut self) -> Result<RevisionId, crate::EnvError> {
                        Err(crate::EnvError::RevisionIdExhausted)
                    }
                    fn advance_past_state(&mut self, _view: &symbiote_kernel::ExecutionView<'_>) {}
                    fn diagnostic_timestamp(&self) -> symbiote_event_log::DiagnosticTimestamp {
                        symbiote_event_log::DiagnosticTimestamp::new(1)
                    }
                }
                let mut pend_err = PendingWorkerReport::<u16>::new(
                    WorkerReport::Started { job: j1 },
                    None,
                    ReportOrigin::Polled,
                );
                prop_assert!(pend_err.ensure_event_id(&mut FailingEnv).is_err());
            }

            // 2. PersistedState: SnapshotConflict in restore_rejected_ids, preexisting accepted in
            //    ensure_empty_store_for_fresh_start, non-MissingContext replay_store error,
            //    and PersistedOutcome::CapacityExceeded in apply_and_persist_with_origin.
            let mut conflict_store = InMemoryEventLogStore::new();
            let mut conflict_log = symbiote_event_log::EventLog::<Fact>::new();
            if let Ok(bad_ev_id) = EventId::try_new(1, 1)
                && let Ok(bad_fact_ev) = conflict_log.admit(
                    Proposal::<Fact, ()>::new(bad_ev_id, Fact::JobRunning { job: j1, causes: Vec::new() }),
                    |_, _| Ok::<(), ()>(()),
                )
            {
                let _ = conflict_store.persist_accepted(&bad_fact_ev);
                // Non-empty accepted blocks fresh start.
                let ps_non_empty = PersistedState::new(conflict_store.clone());
                prop_assert_eq!(ps_non_empty.ensure_empty_store_for_fresh_start(), Err(RuntimeError::StoreNotEmpty));
                // Invalid accepted sequence fails replay_store with Kernel error (not MissingContext).
                let replay_kernel_err = PersistedState::replay_store(&conflict_store, &ContextStore::<u16>::new());
                prop_assert!(matches!(replay_kernel_err, Err(RuntimeError::Kernel(_))), "expected Kernel error");
                // Snapshot with same ID in both accepted and rejected triggers SnapshotConflict in restore_rejected_ids.
                let valid_snap_store = c3.store().inner.clone();
                if let Some(first_acc) = valid_snap_store.load_snapshot().ok().and_then(|s| s.accepted.first().cloned()) {
                    struct ConflictSnapStore(EventLogSnapshot);
                    impl EventLogStore for ConflictSnapStore {
                        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> { Ok(self.0.clone()) }
                        fn persist_accepted(&mut self, _: &Accepted<Fact>) -> Result<(), StoreError> { Ok(()) }
                        fn persist_rejected(&mut self, _: EventId, _: &str) -> Result<(), StoreError> { Ok(()) }
                    }
                    let mut bad_snap = valid_snap_store.load_snapshot().unwrap_or_default();
                    bad_snap.rejected.push(first_acc.id());
                    let conflict_res = PersistedState::replay_store(&ConflictSnapStore(bad_snap.clone()), c3.contexts());
                    prop_assert_eq!(conflict_res.err(), Some(RuntimeError::SnapshotConflict(first_acc.id())));
                    // Also trigger restore_rejected_ids conflict during MissingContext path in replay_store.
                    let conflict_missing_res = PersistedState::replay_store(&ConflictSnapStore(bad_snap), &ContextStore::<u16>::new());
                    prop_assert_eq!(conflict_missing_res.err(), Some(RuntimeError::SnapshotConflict(first_acc.id())));
                }
                // PersistedOutcome::CapacityExceeded on apply_and_persist_with_origin.
                let mut ps_cap1 = PersistedState::with_max_events(
                    InMemoryEventLogStore::new(),
                    EventCapacity::const_new::<1>(),
                );
                let mut ctx_cap1 = ContextStore::<u16>::new();
                if let Ok(cid1) = ctx_cap1.intern(Context::empty())
                    && let Ok(e1) = EventId::try_new(1, 1)
                    && let Ok(e2) = EventId::try_new(1, 2)
                {
                    drop(ps_cap1.apply_and_persist(
                        Proposal::<Command, ()>::new(
                            e1,
                            Command::StartSession {
                                session: s1,
                                workflow: wf.clone(),
                                initial_context_id: cid1,
                                entry_outcome: tag,
                                run_salt: None,
                            },
                        ),
                        &ctx_cap1,
                    ));
                    let cap_out = ps_cap1.apply_and_persist(
                        Proposal::<Command, ()>::new(e2, Command::PauseAdmissions),
                        &ctx_cap1,
                    );
                    prop_assert!(matches!(cap_out, Ok(super::super::persisted::PersistedOutcome::CapacityExceeded)), "expected CapacityExceeded");
                }
            }

            // 3. Same concrete Coordinator type (FullScriptedStore + FullScriptedWorker + FaultContextSink)
            //    for commands.rs + tick.rs: owned-job probe failure, resolve_in_doubt_cancelled error,
            //    record_retry_evidence error, EventLogCapacityExceeded, Refused, RejectSplice,
            //    Stuck diagnosis, session_pending_guidance delivery, worker_mut sync (DroppedCapped,
            //    AcknowledgedPersisted, RetainedUnresolved), holds_another & reused in acknowledge_pending_report,
            //    may_be_of_another_worker fencing, and already-cancel-requested Running job in cancelled session.
            let mut cm = Coordinator::with_context_sink(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
            )
            .with_artifact_store(FailingArtifactStore::default());
            // Unstarted pause_admissions -> Refused on this concrete Coordinator type.
            let ref_cm = cm.pause_admissions();
            prop_assert!(matches!(ref_cm, Err(RuntimeError::Refused { .. })), "expected Refused on cm");
            // Fresh coordinator for lifecycle + commands + splice rejection.
            let mut cm2 = Coordinator::with_context_sink(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
            )
            .with_artifact_store(FailingArtifactStore::default());
            prop_assert!(cm2.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            if let Ok(sg) = SteeringGuidance::try_new("sess-guide".to_owned()) {
                prop_assert!(cm2.inject_session_guidance(s1, sg).is_ok());
            }
            prop_assert!(matches!(cm2.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
            // Dispatch with session_pending_guidance non-empty!
            prop_assert!(matches!(cm2.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1
            // While worker owns j1: mark_in_doubt, resolve_in_doubt_cancelled, record_retry_evidence all fail with WorkerStillOwnsJob.
            prop_assert_eq!(cm2.mark_in_doubt(j1), Err(RuntimeError::WorkerStillOwnsJob(j1)));
            prop_assert_eq!(cm2.resolve_in_doubt_cancelled(j1), Err(RuntimeError::WorkerStillOwnsJob(j1)));
            prop_assert_eq!(
                cm2.record_retry_evidence(j1, RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>())),
                Err(RuntimeError::WorkerStillOwnsJob(j1))
            );
            // Started + Succeeded with oversized inline expansion -> SpliceRejected!
            cm2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, Some(seq1)));
            prop_assert!(matches!(cm2.tick(), Ok(TickOutcome::Progressed(_))));
            if let Ok(oversized_child) = sequence(vec![CapabilityId::const_new::<2>(); symbiote_petri::MAX_PLACES - 1]) {
                cm2.worker_mut().reports.push_back((
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec![1],
                        expansion: Some(ExpansionProposal::Inline(oversized_child)),
                    },
                    Some(seq2),
                ));
                prop_assert!(matches!(cm2.tick(), Ok(TickOutcome::Progressed(_)))); // Succeeded
                prop_assert!(cm2.has_ready_structural_work()); // pending_expansions non-empty!
                let rej_splice = cm2.tick();
                prop_assert!(
                    matches!(rej_splice, Ok(TickOutcome::Progressed(ref a)) if matches!(a.payload(), Fact::SpliceRejected { .. })),
                    "expected SpliceRejected"
                );
            }
            // Test sync_worker_after_mut AcknowledgedPersisted & RetainedUnresolved & holds_another + reused!
            cm2.worker_mut().unacked = Some((WorkerReport::Started { job: j1 }, Some(seq1)));
            prop_assert!(cm2.tick().is_ok()); // AcknowledgedPersisted via worker_mut sync!
            // Reused sequence number with DIFFERENT report -> RetainedUnresolved -> ReportDropped(NumberUsed)!
            cm2.worker_mut().unacked = Some((WorkerReport::InDoubt { job: j1 }, Some(seq1)));
            let reused_drop = cm2.tick();
            prop_assert!(
                matches!(reused_drop, Ok(TickOutcome::ReportDropped { cause: ReportDropCause::NumberUsed { other_recorded: true, .. }, .. })),
                "expected NumberUsed drop"
            );
            // Test pending_reports with origin=Held settling a terminal fact -> may_be_of_another_worker() fences worker!
            let mut cm_fence = Coordinator::with_context_sink(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
            )
            .with_artifact_store(FailingArtifactStore::default());
            prop_assert!(cm_fence.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            prop_assert!(matches!(cm_fence.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(matches!(cm_fence.tick(), Ok(TickOutcome::Progressed(_))));
            cm_fence.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
            prop_assert!(matches!(cm_fence.tick(), Ok(TickOutcome::Progressed(_))));
            // Place terminal report in worker.unacked AND call worker_mut() so sync queues it as ReportOrigin::Held!
            cm_fence.worker_mut().unacked = Some((
                WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError },
                None,
            ));
            prop_assert!(matches!(cm_fence.tick(), Ok(TickOutcome::Progressed(_))));
            // Now fill late notifications to cap, put a capped late notification in worker.unacked via worker_mut() -> sync returns DroppedCapped!
            for _ in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                cm_fence.worker_mut().reports.push_back((
                    WorkerReport::LateNotification { job: j1, detail: "f".to_owned() },
                    None,
                ));
                prop_assert!(matches!(cm_fence.tick(), Ok(TickOutcome::Progressed(_))));
            }
            cm_fence.worker_mut().unacked = Some((
                WorkerReport::LateNotification { job: j1, detail: "cap-sync".to_owned() },
                None,
            ));
            prop_assert!(cm_fence.tick().is_ok());
            // EventLogCapacityExceeded on cm_fence with EventCapacity=1.
            let mut cm_cap = Coordinator::with_context_sink(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
            )
            .with_artifact_store(FailingArtifactStore::default());
            cm_cap.persisted = PersistedState::with_max_events(
                FullScriptedStore::default(),
                EventCapacity::const_new::<1>(),
            );
            prop_assert!(cm_cap.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            prop_assert_eq!(cm_cap.pause_admissions(), Err(RuntimeError::EventLogCapacityExceeded));
            // Stuck diagnosis on workflow with unmatched GuardTag!
            let mut cm_stuck = Coordinator::with_context_sink(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
            )
            .with_artifact_store(FailingArtifactStore::default());
            // Entry outcome GuardTag(2) does not match explicit transition guard GuardTag(1) -> Stuck!
            if let Ok(tr_g) = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::new(PlaceId::const_new::<1>(), PortKind::Dependency, Some(tag))],
                vec![PlaceId::const_new::<2>()],
                CapabilityId::const_new::<1>(),
            ) && let Ok(net_g) = PetriNet::try_new(
                vec![PlaceId::const_new::<1>(), PlaceId::const_new::<2>()],
                vec![tr_g],
            ) && let Ok(wf_g) = WorkflowNet::try_new(
                net_g,
                PlaceId::const_new::<1>(),
                PlaceId::const_new::<2>(),
                Vec::new(),
            ) {
                prop_assert!(
                    cm_stuck
                        .start_session(s1, wf_g, Context::empty(), GuardTag::const_new::<2>())
                        .is_ok()
                );
                prop_assert!(matches!(cm_stuck.tick(), Ok(TickOutcome::Stuck(_))));
                prop_assert!(matches!(cm_stuck.tick_drain_only(), Ok(TickOutcome::Stuck(_))));
            }

            // 4. Cancelled session with already-cancel-requested Running job -> next_cancelled_session_job_action returns None.
            let mut cm_can2 = Coordinator::with_context_sink(
                FullScriptedStore::default(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                FullScriptedWorker::<u16>::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<u16>::new(),
                FaultContextSink::<u16>::default(),
            )
            .with_artifact_store(FailingArtifactStore::default());
            prop_assert!(cm_can2.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
            prop_assert!(matches!(cm_can2.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(matches!(cm_can2.tick(), Ok(TickOutcome::Progressed(_))));
            cm_can2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
            prop_assert!(matches!(cm_can2.tick(), Ok(TickOutcome::Progressed(_))));
            prop_assert!(cm_can2.request_cancel(j1).is_ok());
            prop_assert!(cm_can2.cancel_session(s1).is_ok());
            prop_assert!(matches!(cm_can2.tick(), Ok(TickOutcome::Blocked(_))));

            // 5. report_translate.rs:124 (derive_effective_input LimitExceeded) & 137 (intern ByteLimitExceeded)
            //    + full monomorphized translate_worker_report on FullScriptedStore + FaultContextSink!
            if let Some(two_atom_wf) = build_two_input_atomic_wf() {
                let mut ps_lim = PersistedState::new(FullScriptedStore::default());
                let mut ctx_lim = ContextStore::<u16>::new();
                let mut env_lim = DeterministicEnv::new();
                if let Ok(c_empty) = ctx_lim.intern(Context::empty())
                    && let Ok(ctx_a) = Context::try_new(half_a)
                    && let Ok(c_a) = ctx_lim.intern(ctx_a)
                    && let Ok(ctx_b) = Context::try_new(half_b)
                    && let Ok(c_b) = ctx_lim.intern(ctx_b)
                {
                    let mut ap = |ps: &mut PersistedState<FullScriptedStore>, prod: symbiote_event_log::ProducerId, cmd: Command| {
                        if let Ok(id) = env_lim.next_event_id(prod) {
                            drop(ps.apply_and_persist(Proposal::<Command, ()>::new(id, cmd), &ctx_lim));
                        }
                    };
                    ap(&mut ps_lim, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                        session: s1, workflow: two_atom_wf, initial_context_id: c_empty, entry_outcome: tag, run_salt: None,
                    });
                    if let Some(r1) = ps_lim.view().ready_atomic_transitions().into_iter().next() {
                        ap(&mut ps_lim, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                            scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                        });
                        ap(&mut ps_lim, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                            job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                        });
                        ap(&mut ps_lim, WORKER_PRODUCER, Command::MarkRunning { job: j1 });
                        ap(&mut ps_lim, WORKER_PRODUCER, Command::ReportSuccess {
                            job: j1, outcome: tag, output_context_id: c_empty, proposed_expansion: None,
                        });
                    }
                    let j2 = JobId::const_new::<2>();
                    let j3 = JobId::const_new::<3>();
                    let j4 = JobId::const_new::<4>();
                    for (j, out_c) in [(j2, c_a), (j3, c_b)] {
                        if let Some(r) = ps_lim.view().ready_atomic_transitions().into_iter().next() {
                            ap(&mut ps_lim, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                scope: r.scope, job: j, transition: r.transition, selected_indices: r.selected_indices,
                            });
                            ap(&mut ps_lim, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                job: j, deadline_epoch_ms: None, producer_descriptor_id: None,
                            });
                            ap(&mut ps_lim, WORKER_PRODUCER, Command::MarkRunning { job: j });
                            ap(&mut ps_lim, WORKER_PRODUCER, Command::ReportSuccess {
                                job: j, outcome: tag, output_context_id: out_c, proposed_expansion: None,
                            });
                        }
                    }
                    if let Some(r4) = ps_lim.view().ready_atomic_transitions().into_iter().next() {
                        ap(&mut ps_lim, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                            scope: r4.scope, job: j4, transition: r4.transition, selected_indices: r4.selected_indices,
                        });
                        ap(&mut ps_lim, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                            job: j4, deadline_epoch_ms: None, producer_descriptor_id: None,
                        });
                        ap(&mut ps_lim, WORKER_PRODUCER, Command::MarkRunning { job: j4 });
                        // j4 is Running with two distinct inputs totaling 260 > 256 -> translate_worker_report hits line 124!
                        let tr_lim = translate_worker_report(
                            &ps_lim,
                            &cat,
                            &mut ctx_lim,
                            &mut tr_sink,
                            &WorkerReport::Succeeded { job: j4, outcome: tag, context_delta: Vec::new(), expansion: None },
                        );
                        prop_assert_eq!(
                            tr_lim,
                            Ok((Command::ReportFailure { job: j4, reason: FailureKind::ValidationRejected }, None))
                        );
                    }
                }
            }
            // intern_with_persist returning Ok(Err(ContextError::ByteLimitExceeded)) at report_translate.rs:137.
            {
                let mut ps_b = PersistedState::new(FullScriptedStore::default());
                let mut ctx_b = ContextStore::<LargeItem>::new();
                let mut sink_b = FaultContextSink::<LargeItem>::default();
                if let Ok(c_empty) = ctx_b.intern(Context::empty())
                    && let Ok(e1) = EventId::try_new(1, 1)
                    && let Ok(e2) = EventId::try_new(1, 2)
                    && let Ok(e3) = EventId::try_new(1, 3)
                    && let Ok(e4) = EventId::try_new(2, 1)
                {
                    drop(ps_b.apply_and_persist(
                        Proposal::<Command, ()>::new(e1, Command::StartSession {
                            session: s1, workflow: wf.clone(), initial_context_id: c_empty, entry_outcome: tag, run_salt: None,
                        }),
                        &ctx_b,
                    ));
                    if let Some(r1) = ps_b.view().ready_atomic_transitions().into_iter().next() {
                        drop(ps_b.apply_and_persist(
                            Proposal::<Command, ()>::new(e2, Command::CreateJob {
                                scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                            }),
                            &ctx_b,
                        ));
                        drop(ps_b.apply_and_persist(
                            Proposal::<Command, ()>::new(e3, Command::SubmitJob {
                                job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                            }),
                            &ctx_b,
                        ));
                        drop(ps_b.apply_and_persist(
                            Proposal::<Command, ()>::new(e4, Command::MarkRunning { job: j1 }),
                            &ctx_b,
                        ));
                        let huge_item = LargeItem(vec![0xBB; symbiote_context::MAX_CONTEXT_TOTAL_BYTES + 1]);
                        let tr_byte = translate_worker_report(
                            &ps_b,
                            &cat,
                            &mut ctx_b,
                            &mut sink_b,
                            &WorkerReport::Succeeded {
                                job: j1,
                                outcome: tag,
                                context_delta: vec![huge_item],
                                expansion: None,
                            },
                        );
                        prop_assert_eq!(
                            tr_byte,
                            Ok((Command::ReportFailure { job: j1, reason: FailureKind::ValidationRejected }, None))
                        );
                    }
                }
            }

            // 6. Remaining reconcile.rs tiny branches: Failed(CapabilityError) match/mismatch,
            //    Failed(ValidationRejected) metadata mismatches, Succeeded (None, None) & outcome mismatch,
            //    is_capped_retry_evidence with cancel_requested, is_unacknowledged_report_already_persisted wrapper,
            //    and compute_worker_report_cursors with job_report_cursor present + digest absent.
            {
                let mut c_r = Coordinator::with_context_sink(
                    FullScriptedStore::default(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    FullScriptedWorker::<u16>::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<u16>::new(),
                    FaultContextSink::<u16>::default(),
                )
                .with_artifact_store(FailingArtifactStore::default());
                prop_assert!(c_r.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                prop_assert!(matches!(c_r.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(matches!(c_r.tick(), Ok(TickOutcome::Progressed(_))));
                c_r.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                prop_assert!(matches!(c_r.tick(), Ok(TickOutcome::Progressed(_))));
                prop_assert!(c_r.request_cancel(j1).is_ok());
                c_r.worker_mut().owned_jobs.clear();
                prop_assert!(c_r.mark_in_doubt(j1).is_ok());
                // InDoubt + cancel_requested -> is_capped_retry_evidence returns true (reconcile.rs:751-752)!
                let cap_ev_cancel = WorkerReport::<u16>::RetryEvidence {
                    job: j1,
                    evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<1>()),
                };
                prop_assert!(is_capped_retry_evidence(c_r.view(), &cap_ev_cancel));
                // unsequenced_report_waits_in_queue for RetryEvidence (reconcile.rs:839).
                let mut q_ev = VecDeque::new();
                q_ev.push_back(PendingWorkerReport::new(cap_ev_cancel.clone(), Some(seq1), ReportOrigin::Held));
                prop_assert!(!unsequenced_report_waits_in_queue(&cap_ev_cancel, &q_ev));
                q_ev.push_back(PendingWorkerReport::new(cap_ev_cancel.clone(), None, ReportOrigin::Held));
                prop_assert!(unsequenced_report_waits_in_queue(&cap_ev_cancel, &q_ev));
                // Failed(CapabilityError) persisted -> exercise is_unacknowledged_report_already_persisted & mismatches.
                c_r.worker_mut().reports.push_back((
                    WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError },
                    None,
                ));
                prop_assert!(matches!(c_r.tick(), Ok(TickOutcome::Progressed(_))));
                let cap_fail_rep = WorkerReport::<u16>::Failed { job: j1, reason: FailureKind::CapabilityError };
                let empty_m = BTreeMap::new();
                let empty_r = BTreeMap::new();
                prop_assert!(super::super::reconcile::is_unacknowledged_report_already_persisted(
                    &c_r.persisted, &cat, c_r.contexts(), &empty_m, &empty_r, &cap_fail_rep
                ));
                // Metadata with report_digest=None and job_report_cursor=Some -> may_have_number(false, true) == false!
                let mut meta_cursor_only = BTreeMap::new();
                for ev in c_r.view().event_log().accepted() {
                    if *ev.id().producer() == WORKER_PRODUCER.as_u16() {
                        drop(meta_cursor_only.insert(
                            ev.id(),
                            AcceptedReportMetadata {
                                report_digest: None,
                                job_report_cursor: Some((j1, JobReportCursor::Next(seq2))),
                                ..AcceptedReportMetadata::default()
                            },
                        ));
                    }
                }
                let cur_map = compute_worker_report_cursors(c_r.view(), c_r.store(), &meta_cursor_only, None);
                prop_assert!(cur_map.contains_key(&j1));
            }

            // K. Final surgical closure for remaining per-instantiation & branch misses across
            //    coordinator.rs, commands.rs, persisted.rs, reconcile.rs, report_translate.rs, tick.rs!
            {
                // 1. ToggleEnv on PendingWorkerReport::ensure_event_id covers Ok(None), Ok(Some), Err on one Env type.
                struct ToggleEnv {
                    fail: bool,
                    inner: DeterministicEnv,
                }
                impl RuntimeEnv for ToggleEnv {
                    fn next_event_id(&mut self, p: symbiote_event_log::ProducerId) -> Result<EventId, crate::EnvError> {
                        if self.fail {
                            Err(crate::EnvError::EventSeqExhausted(p))
                        } else {
                            self.inner.next_event_id(p)
                        }
                    }
                    fn next_job_id(&mut self) -> Result<JobId, crate::EnvError> { self.inner.next_job_id() }
                    fn next_scope_id(&mut self) -> Result<symbiote_kernel::ScopeInstanceId, crate::EnvError> {
                        self.inner.next_scope_id()
                    }
                    fn next_revision_id(&mut self) -> Result<RevisionId, crate::EnvError> {
                        self.inner.next_revision_id()
                    }
                    fn advance_past_state(&mut self, view: &symbiote_kernel::ExecutionView<'_>) {
                        self.inner.advance_past_state(view);
                    }
                    fn diagnostic_timestamp(&self) -> symbiote_event_log::DiagnosticTimestamp {
                        self.inner.diagnostic_timestamp()
                    }
                }
                let mut tenv = ToggleEnv { fail: true, inner: DeterministicEnv::new() };
                let mut p_rep = PendingWorkerReport::<u16>::new(WorkerReport::Started { job: j1 }, None, ReportOrigin::Polled);
                prop_assert!(p_rep.ensure_event_id(&mut tenv).is_err());
                tenv.fail = false;
                let id_a = p_rep.ensure_event_id(&mut tenv);
                let id_b = p_rep.ensure_event_id(&mut tenv);
                prop_assert_eq!(id_a, id_b);

                // 2. Single-type FullScriptedStore + FaultContextSink + FullScriptedWorker<u16> + FailingArtifactStore
                //    covering ALL tick.rs, commands.rs, coordinator.rs, persisted.rs, report_translate.rs paths!
                let mk = |cap: u16| {
                    Coordinator::with_context_sink_and_artifact_store(
                        FullScriptedStore::default(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        FullScriptedWorker::<u16>::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(
                            Capacity::try_from_usize(usize::from(cap)).unwrap_or(Capacity::const_new::<1>()),
                            CausalFifoRanker,
                        ),
                        ContextStore::<u16>::new(),
                        FaultContextSink::<u16>::default(),
                        FailingArtifactStore::default(),
                    )
                };

                // 2a. Simple composite workflow with expansion=None -> EnterComposite, child runs, ExitComposite, Completed!
                if let Some(comp_wf) = build_simple_composite_wf() {
                    let mut tc = mk(2);
                    prop_assert!(tc.start_session(s1, comp_wf.clone(), Context::empty(), tag).is_ok());
                    prop_assert!(tc.has_ready_structural_work()); // ready_composite_entries (tick.rs:709)
                    prop_assert!(matches!(tc.tick(), Ok(TickOutcome::Progressed(_)))); // EnterComposite
                    prop_assert!(matches!(tc.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
                    prop_assert!(matches!(tc.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1
                    tc.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, Some(seq1)));
                    tc.worker_mut().reports.push_back((
                        WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: vec![5], expansion: None },
                        Some(seq2),
                    ));
                    prop_assert!(matches!(tc.tick(), Ok(TickOutcome::Progressed(_)))); // Started
                    prop_assert!(matches!(tc.tick(), Ok(TickOutcome::Progressed(_)))); // Succeeded
                    prop_assert!(tc.has_ready_structural_work()); // ready_composite_exits (tick.rs:708)!
                    prop_assert!(matches!(tc.tick(), Ok(TickOutcome::Progressed(_)))); // ExitComposite (tick.rs:229-234)!
                    prop_assert!(matches!(tc.tick(), Ok(TickOutcome::Completed(_))));
                    prop_assert!(matches!(tc.tick_drain_only(), Ok(TickOutcome::Completed(_))));
                    // Test enter_ready_composite with:
                    // 1. Frozen ContextStore (next_id=None) -> ContextError::LimitExceeded (tick.rs:683)
                    // 2. Missing join input context (only initial ContextId(1) retained so worker binding stays valid) -> KernelError::MissingContext (tick.rs:701)!
                    if let Some(two_comp_wf) = build_two_input_composite_wf() {
                        let mut tc_exhaust = mk(2);
                        prop_assert!(tc_exhaust.start_session(s1, two_comp_wf, Context::empty(), tag).is_ok());
                        for _ in 0..2 {
                            prop_assert!(matches!(tc_exhaust.tick(), Ok(TickOutcome::Progressed(_))));
                        }
                        tc_exhaust.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                        tc_exhaust.worker_mut().reports.push_back((
                            WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                            None,
                        ));
                        for _ in 0..6 {
                            prop_assert!(matches!(tc_exhaust.tick(), Ok(TickOutcome::Progressed(_))));
                        }
                        let j2 = JobId::const_new::<2>();
                        let j3 = JobId::const_new::<3>();
                        tc_exhaust.worker_mut().reports.push_back((WorkerReport::Started { job: j2 }, None));
                        tc_exhaust.worker_mut().reports.push_back((
                            WorkerReport::Succeeded { job: j2, outcome: tag, context_delta: vec![11], expansion: None },
                            None,
                        ));
                        tc_exhaust.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                        tc_exhaust.worker_mut().reports.push_back((
                            WorkerReport::Succeeded { job: j3, outcome: tag, context_delta: vec![12], expansion: None },
                            None,
                        ));
                        for _ in 0..4 {
                            prop_assert!(matches!(tc_exhaust.tick(), Ok(TickOutcome::Progressed(_))));
                        }
                        // First freeze ContextStore with next_id = None while preserving existing IDs -> ContextError::LimitExceeded!
                        let existing: Vec<(ContextId, Context<u16>)> = tc_exhaust.contexts.entries();
                        if let Ok(frozen) = ContextStore::from_entries_with_next_id(existing, None) {
                            tc_exhaust.contexts = frozen;
                            prop_assert_eq!(
                                tc_exhaust.tick(),
                                Err(RuntimeError::Context(symbiote_context::ContextError::LimitExceeded))
                            );
                        }
                        // Now retain only the session's initial ContextId(1) so session binding stays valid,
                        // while the composite's join inputs are missing -> KernelError::MissingContext!
                        let mut only_init = ContextStore::<u16>::new();
                        let _ = only_init.intern(Context::empty());
                        tc_exhaust.contexts = only_init;
                        prop_assert!(matches!(tc_exhaust.tick(), Err(RuntimeError::Kernel(_))));
                    }
                }

                // 2b. Report translate (report_translate.rs:137) with frozen ContextStore (next_id=None) -> ContextError::LimitExceeded,
                //     plus ALL branches of translate_worker_report on ONE concrete (FullScriptedStore, InMemoryPatternCatalog, FaultContextSink<u16>)!
                {
                    let mut tr_coord = mk(2);
                    prop_assert!(tr_coord.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    prop_assert!(matches!(tr_coord.tick(), Ok(TickOutcome::Progressed(_)))); // Created j1
                    let mut tr_cat = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                    if let Ok(pid) = PatternId::try_new("p/tr".to_owned()) {
                        drop(tr_cat.register(Pattern::new(pid.clone(), PatternVersion::const_new::<1>(), inline_wf.clone())));
                        let mut ct = tr_coord.contexts().clone();
                        let mut sk = FaultContextSink::<u16>::default();
                        // Failed on Created -> MarkRunning (report_translate.rs:48 true).
                        prop_assert_eq!(
                            translate_worker_report(
                                &tr_coord.persisted, &tr_cat, &mut ct, &mut sk,
                                &WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError },
                            ),
                            Ok((Command::MarkRunning { job: j1 }, None))
                        );
                        // Succeeded on Created (non-Running) -> early return.
                        let succ_created_res = translate_worker_report(
                            &tr_coord.persisted, &tr_cat, &mut ct, &mut sk,
                            &WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                        );
                        prop_assert!(succ_created_res.is_ok(), "succeeded on Created");
                        // Advance to Running!
                        prop_assert!(matches!(tr_coord.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob
                        tr_coord.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                        prop_assert!(matches!(tr_coord.tick(), Ok(TickOutcome::Progressed(_)))); // Running
                        // Unknown pattern -> ValidationRejected.
                        if let Ok(unk_pid) = PatternId::try_new("p/missing".to_owned()) {
                            prop_assert_eq!(
                                translate_worker_report(
                                    &tr_coord.persisted, &tr_cat, &mut ct, &mut sk,
                                    &WorkerReport::Succeeded {
                                        job: j1, outcome: tag, context_delta: Vec::new(),
                                        expansion: Some(ExpansionProposal::PatternRef { id: unk_pid, version: None }),
                                    },
                                ),
                                Ok((Command::ReportFailure { job: j1, reason: FailureKind::ValidationRejected }, None))
                            );
                        }
                        // Valid pattern + happy-path Succeeded.
                        let succ_pat_res = translate_worker_report(
                            &tr_coord.persisted, &tr_cat, &mut ct, &mut sk,
                            &WorkerReport::Succeeded {
                                job: j1, outcome: tag, context_delta: vec![1],
                                expansion: Some(ExpansionProposal::PatternRef { id: pid.clone(), version: None }),
                            },
                        );
                        prop_assert!(succ_pat_res.is_ok(), "succeeded with pattern");
                        // MissingContext -> KernelError.
                        let mut empty_ct = ContextStore::<u16>::new();
                        let miss_res = translate_worker_report(
                            &tr_coord.persisted, &tr_cat, &mut empty_ct, &mut sk,
                            &WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                        );
                        prop_assert!(matches!(miss_res, Err(RuntimeError::Kernel(_))), "expected Kernel err");
                        // Extend overflow -> ValidationRejected.
                        prop_assert_eq!(
                            translate_worker_report(
                                &tr_coord.persisted, &tr_cat, &mut ct, &mut sk,
                                &WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: vec![1; MAX_CONTEXT_ITEMS + 1], expansion: None },
                            ),
                            Ok((Command::ReportFailure { job: j1, reason: FailureKind::ValidationRejected }, None))
                        );
                        // Frozen ContextStore -> Ok(Err(ContextError::LimitExceeded)) -> report_translate.rs:137!
                        let existing: Vec<(ContextId, Context<u16>)> = ct.entries();
                        if let Ok(mut frozen_ct) = ContextStore::from_entries_with_next_id(existing, None) {
                            prop_assert_eq!(
                                translate_worker_report(
                                    &tr_coord.persisted, &tr_cat, &mut frozen_ct, &mut sk,
                                    &WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: vec![77], expansion: None },
                                ),
                                Err(RuntimeError::Context(symbiote_context::ContextError::LimitExceeded))
                            );
                        }
                        // Permanent sink error -> ValidationRejected; transient sink error -> Store; ensure_persisted error -> Store.
                        let mut perm_sk = FaultContextSink::<u16> {
                            fail_persist: Some(StoreError::RecordTooLarge { actual: 99, limit: 1 }),
                            ..FaultContextSink::default()
                        };
                        prop_assert_eq!(
                            translate_worker_report(
                                &tr_coord.persisted, &tr_cat, &mut ct, &mut perm_sk,
                                &WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: vec![88], expansion: None },
                            ),
                            Ok((Command::ReportFailure { job: j1, reason: FailureKind::ValidationRejected }, None))
                        );
                        let mut trans_sk = FaultContextSink::<u16> {
                            fail_persist: Some(StoreError::LockHeld),
                            ..FaultContextSink::default()
                        };
                        prop_assert_eq!(
                            translate_worker_report(
                                &tr_coord.persisted, &tr_cat, &mut ct, &mut trans_sk,
                                &WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: vec![89], expansion: None },
                            ),
                            Err(RuntimeError::Store(StoreError::LockHeld))
                        );
                        let mut ens_sk = FaultContextSink::<u16> {
                            fail_ensure: Some(StoreError::LockHeld),
                            ..FaultContextSink::default()
                        };
                        prop_assert_eq!(
                            translate_worker_report(
                                &tr_coord.persisted, &tr_cat, &mut ct, &mut ens_sk,
                                &WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: vec![90], expansion: None },
                            ),
                            Err(RuntimeError::Store(StoreError::LockHeld))
                        );
                        // Actually succeed j1 in tr_coord with PatternRef (so resolved_pattern metadata is stored!)
                        // and call is_unacknowledged_report_already_persisted wrapper -> hits reconcile.rs:601!
                        let rep_tr_pat = WorkerReport::<u16>::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: Vec::new(),
                            expansion: Some(ExpansionProposal::PatternRef {
                                id: pid.clone(),
                                version: Some(PatternVersion::const_new::<1>()),
                            }),
                        };
                        drop(tr_coord.catalog.register(Pattern::new(pid, PatternVersion::const_new::<1>(), inline_wf.clone())));
                        // First test transient StoreError on AcceptedJobSucceeded (tick.rs:472:24 false)!
                        tr_coord.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                        tr_coord.worker_mut().reports.push_back((rep_tr_pat.clone(), None));
                        prop_assert_eq!(tr_coord.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                        // Now succeed cleanly (also with pending report origin Displaced via worker_mut() -> hits tick.rs:269 & 560:32!)
                        let _ = tr_coord.worker_mut();
                        prop_assert!(matches!(tr_coord.tick(), Ok(TickOutcome::Progressed(_))));
                        prop_assert!(super::super::reconcile::is_unacknowledged_report_already_persisted(
                            &tr_coord.persisted,
                            &tr_cat,
                            tr_coord.contexts(),
                            &tr_coord.persisted_report_metadata,
                            &BTreeMap::new(),
                            &rep_tr_pat
                        ));
                        // Also test wrapper without stored metadata -> calls resolve_proposal closure (reconcile.rs:601)!
                        let mut bare_store = InMemoryEventLogStore::new();
                        for ev in tr_coord.persisted.view().event_log().accepted() {
                            let _ = bare_store.persist_accepted(ev);
                        }
                        if let Ok(ps_bare) = PersistedState::recover(bare_store, tr_coord.contexts()) {
                            prop_assert!(super::super::reconcile::is_unacknowledged_report_already_persisted(
                                &ps_bare,
                                &tr_cat,
                                tr_coord.contexts(),
                                &BTreeMap::new(),
                                &BTreeMap::new(),
                                &rep_tr_pat
                            ));
                        }
                    }
                }

                // 2c. acknowledge_pending_report holds_another & reused (tick.rs:506-521),
                //     MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK when Blocked (tick.rs:180:54 false),
                //     apply_coordinator_command_with_id Refused (tick.rs:598),
                //     and try_recover_with_context_sink ALL error paths on FullScriptedStore!
                if let Some(fork_wf) = build_two_input_composite_wf() {
                    let mut tc_ack = mk(2);
                    prop_assert!(tc_ack.start_session(s1, fork_wf, Context::empty(), tag).is_ok());
                    prop_assert!(matches!(tc_ack.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
                    prop_assert!(matches!(tc_ack.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1
                    // Queue seq1=Started in pending_reports, while worker.unacked holds a DIFFERENT report (seq1=InDoubt)!
                    tc_ack.pending_reports.push_back(PendingWorkerReport::new(
                        WorkerReport::Started { job: j1 },
                        Some(seq1),
                        ReportOrigin::Polled,
                    ));
                    tc_ack.worker.unacked = Some((WorkerReport::InDoubt { job: j1 }, Some(seq1)));
                    // Tick settles pending Started (seq1): holds_another is true (unacked=InDoubt != Started),
                    // AND reused == Some(j1) (unacked=InDoubt has reused seq1 different from persisted Started)!
                    prop_assert!(matches!(tc_ack.tick(), Ok(TickOutcome::Progressed(_))));
                    // Also test apply_coordinator_command_with_id returning Refused!
                    if let Ok(eid_ref) = EventId::try_new(1, 90) {
                        let ref_out = tc_ack.apply_coordinator_command_with_id(eid_ref, Command::ResumeAdmissions);
                        prop_assert!(matches!(ref_out, Err((RuntimeError::Refused { .. }, _))), "expected Refused");
                    }
                    // Complete j1 so fork produces j2 and j3; fail j2 while j3 stays Submitted (Blocked!).
                    tc_ack.worker_mut().unacked = None;
                    tc_ack.worker_mut().reports.push_back((
                        WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                        None,
                    ));
                    prop_assert!(matches!(tc_ack.tick(), Ok(TickOutcome::Progressed(_)))); // j1 Succeeded
                    for _ in 0..4 {
                        prop_assert!(matches!(tc_ack.tick(), Ok(TickOutcome::Progressed(_)))); // Create/Submit j2 & j3
                    }
                    let j2 = JobId::const_new::<2>();
                    tc_ack.worker_mut().reports.push_back((
                        WorkerReport::Failed { job: j2, reason: FailureKind::CapabilityError },
                        None,
                    ));
                    prop_assert!(matches!(tc_ack.tick(), Ok(TickOutcome::Progressed(_)))); // j2 Failed
                    for _ in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        tc_ack.worker_mut().reports.push_back((
                            WorkerReport::LateNotification { job: j2, detail: "fill".to_owned() },
                            None,
                        ));
                        prop_assert!(matches!(tc_ack.tick(), Ok(TickOutcome::Progressed(_))));
                    }
                    for _ in 0..=MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                        tc_ack.worker_mut().reports.push_back((
                            WorkerReport::LateNotification { job: j2, detail: "flood-blk".to_owned() },
                            None,
                        ));
                    }
                    // j3 is still Submitted -> diagnosis is Blocked (tick.rs:180:54 false)!
                    prop_assert!(matches!(tc_ack.tick(), Ok(TickOutcome::Blocked(_))));

                    // try_recover_with_context_sink on FullScriptedStore hitting:
                    // (a) verify_or_bind_worker Err, (b) reconcile Err (fail_cursor)!
                    let snap_inner = tc_ack.store().inner.clone();
                    let snap_ctxs = tc_ack.contexts().clone();
                    let bad_b = SessionBinding::new(
                        SessionId::const_new::<88>(),
                        crate::SessionOriginDigest::from_u128(0xBEEF),
                    );
                    let mut wrong_w = FullScriptedWorker::<u16>::default();
                    let _ = wrong_w.bind_session(bad_b);
                    let rec_wrong_w = Coordinator::try_recover_with_context_sink(
                        FullScriptedStore { inner: snap_inner.clone(), ..FullScriptedStore::default() },
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        wrong_w,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        snap_ctxs.clone(),
                        FaultContextSink::<u16>::default(),
                    );
                    prop_assert!(rec_wrong_w.is_err(), "wrong worker binding must fail recovery");
                    let mut cap_seq_w = FullScriptedWorker::<u16>::default();
                    if let Some(tc_b) = tc_ack.worker.session_binding() {
                        let _ = cap_seq_w.bind_session_with_context(tc_b, &Context::empty());
                    }
                    cap_seq_w.unacked = Some((
                        WorkerReport::LateNotification { job: j2, detail: "cap-err".to_owned() },
                        Some(JobReportSeq::const_new::<9>()),
                    ));
                    let rec_cap_err = Coordinator::try_recover_with_context_sink(
                        FullScriptedStore { inner: snap_inner.clone(), fail_cursor: true, ..FullScriptedStore::default() },
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        cap_seq_w,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        snap_ctxs.clone(),
                        FaultContextSink::<u16>::default(),
                    );
                    prop_assert!(rec_cap_err.is_err(), "cursor persistence error must fail recovery");
                    // Also cover fail_load, fail_ensure, RetainedUnresolved, and clean Ok recovery on FullScriptedStore!
                    let rec_load_err = Coordinator::try_recover_with_context_sink(
                        FullScriptedStore { inner: snap_inner.clone(), fail_load: true, ..FullScriptedStore::default() },
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        FullScriptedWorker::<u16>::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        snap_ctxs.clone(),
                        FaultContextSink::<u16>::default(),
                    );
                    prop_assert!(rec_load_err.is_err(), "load error must fail recovery");
                    let rec_sink_err = Coordinator::try_recover_with_context_sink(
                        FullScriptedStore { inner: snap_inner.clone(), ..FullScriptedStore::default() },
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        FullScriptedWorker::<u16>::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        snap_ctxs.clone(),
                        FaultContextSink::<u16> {
                            fail_ensure: Some(StoreError::LockHeld),
                            ..FaultContextSink::default()
                        },
                    );
                    prop_assert!(rec_sink_err.is_err(), "sink verification error must fail recovery");
                    let mut held_w = FullScriptedWorker::<u16>::default();
                    if let Some(tc_b) = tc_ack.worker.session_binding() {
                        let _ = held_w.bind_session_with_context(tc_b, &Context::empty());
                    }
                    held_w.unacked = Some((WorkerReport::Started { job: JobId::const_new::<3>() }, None));
                    let rec_held_ok = Coordinator::try_recover_with_context_sink(
                        FullScriptedStore { inner: snap_inner.clone(), ..FullScriptedStore::default() },
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        held_w,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        snap_ctxs.clone(),
                        FaultContextSink::<u16>::default(),
                    );
                    prop_assert!(rec_held_ok.is_ok(), "retained unresolved report recovery must succeed");
                    let rec_clean_ok = Coordinator::try_recover_with_context_sink(
                        FullScriptedStore { inner: snap_inner, ..FullScriptedStore::default() },
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        FullScriptedWorker::<u16>::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        snap_ctxs,
                        FaultContextSink::<u16>::default(),
                    );
                    prop_assert!(rec_clean_ok.is_ok(), "clean recovery must succeed");
                }

                // 2d. Remaining reconcile.rs boolean branches (lines 338, 524, 543, 553-554, 577-578, 601,
                //     636, 659, 668-674, 683-688, 698, 710).
                {
                    let mut st_b = ExecutionState::new();
                    let mut ctx_b = ContextStore::<u16>::new();
                    let mut env_b = DeterministicEnv::new();
                    if let Ok(c0) = ctx_b.intern(Context::empty()) {
                        let mut ap_b = |st: &mut ExecutionState, prod: symbiote_event_log::ProducerId, cmd: Command| -> Option<Accepted<Fact>> {
                            let id = env_b.next_event_id(prod).ok()?;
                            match st.apply_with_contexts_and_persist(Proposal::<Command, ()>::new(id, cmd), &ctx_b, |_| Ok::<(), ()>(())) {
                                Ok(Ok(acc)) => Some(acc),
                                _ => None,
                            }
                        };
                        drop(ap_b(&mut st_b, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                            session: s1, workflow: wf.clone(), initial_context_id: c0, entry_outcome: tag, run_salt: None,
                        }));
                        // Emit non-worker Fact::AdmissionsPaused under WORKER_PRODUCER -> reconcile.rs:338:20 FALSE!
                        drop(ap_b(&mut st_b, WORKER_PRODUCER, Command::PauseAdmissions));
                        drop(ap_b(&mut st_b, WORKER_PRODUCER, Command::ResumeAdmissions));
                        drop(compute_worker_report_cursors(st_b.view(), &InMemoryEventLogStore::new(), &BTreeMap::new(), None));
                        if let Some(r1) = st_b.view().ready_atomic_transitions().into_iter().next() {
                            drop(ap_b(&mut st_b, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                            }));
                            drop(ap_b(&mut st_b, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                            }));
                            drop(ap_b(&mut st_b, WORKER_PRODUCER, Command::MarkRunning { job: j1 }));
                            drop(ap_b(&mut st_b, WORKER_PRODUCER, Command::MarkInDoubt { job: j1 }));
                            // While InDoubt: Started & Reconciled both hit phase != Running false branches!
                            let resolve_p = |p: &ExpansionProposal| p.resolve(&cat);
                            let resolve_e = |id: &PatternId, ver: PatternVersion| cat.get(id, ver).map(|p| p.workflow().clone());
                            let em = BTreeMap::new();
                            let er = BTreeMap::new();
                            let rep_st = WorkerReport::<u16>::Started { job: j1 };
                            let rep_rc = WorkerReport::<u16>::Reconciled { job: j1 };
                            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                st_b.view(), &|_| None, &resolve_p, &resolve_e,
                                &|job: JobId, cs: &ContextStore<u16>| st_b.derive_effective_input(job, cs),
                                &ctx_b, &em, &er, &rep_st
                            ));
                            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                st_b.view(), &|_| None, &resolve_p, &resolve_e,
                                &|job: JobId, cs: &ContextStore<u16>| st_b.derive_effective_input(job, cs),
                                &ctx_b, &em, &er, &rep_rc
                            ));
                            drop(ap_b(&mut st_b, WORKER_PRODUCER, Command::ReconcileRunning { job: j1 }));
                            // Now Running via InDoubt->Running: Started is false (last transition != Submitted->Running)!
                            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                st_b.view(), &|_| None, &resolve_p, &resolve_e,
                                &|job: JobId, cs: &ContextStore<u16>| st_b.derive_effective_input(job, cs),
                                &ctx_b, &em, &er, &rep_st
                            ));
                            // Succeed with expansion=None -> tests (None, None) => true & outcome mismatch!
                            if let Some(succ_ev) = ap_b(&mut st_b, WORKER_PRODUCER, Command::ReportSuccess {
                                job: j1, outcome: tag, output_context_id: c0, proposed_expansion: None,
                            }) {
                                let rep_ok = WorkerReport::<u16>::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None };
                                let rep_bad_out = WorkerReport::<u16>::Succeeded { job: j1, outcome: GuardTag::const_new::<2>(), context_delta: Vec::new(), expansion: None };
                                prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                                    st_b.view(), &|_| None, &resolve_p, &resolve_e,
                                    &|job: JobId, cs: &ContextStore<u16>| st_b.derive_effective_input(job, cs),
                                    &ctx_b, &em, &er, &rep_ok
                                ));
                                prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                    st_b.view(), &|_| None, &resolve_p, &resolve_e,
                                    &|job: JobId, cs: &ContextStore<u16>| st_b.derive_effective_input(job, cs),
                                    &ctx_b, &em, &er, &rep_bad_out
                                ));
                                // Also call wrapper is_unacknowledged_report_already_persisted with PatternRef (hits reconcile.rs:601)!
                                let mut ps_wrap = PersistedState::new(InMemoryEventLogStore::new());
                                for ev in st_b.view().event_log().accepted() {
                                    let _ = ps_wrap.store_mut().persist_accepted(ev);
                                }
                                if let Ok(ps_w) = PersistedState::recover(ps_wrap.store().clone(), &ctx_b)
                                    && let Ok(pid) = PatternId::try_new("p/w".to_owned())
                                {
                                    let mut cat_w = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                                    drop(cat_w.register(Pattern::new(pid.clone(), PatternVersion::const_new::<1>(), inline_wf.clone())));
                                    let rep_p = WorkerReport::<u16>::Succeeded {
                                        job: j1, outcome: tag, context_delta: Vec::new(),
                                        expansion: Some(ExpansionProposal::PatternRef { id: pid, version: Some(PatternVersion::const_new::<1>()) }),
                                    };
                                    prop_assert!(!super::super::reconcile::is_unacknowledged_report_already_persisted(
                                        &ps_w, &cat_w, &ctx_b, &em, &er, &rep_p
                                    ));
                                    // Matching expansion=None hits derive_input closure inside wrapper (reconcile.rs:601)!
                                    prop_assert!(super::super::reconcile::is_unacknowledged_report_already_persisted(
                                        &ps_w, &cat_w, &ctx_b, &em, &er, &rep_ok
                                    ));
                                }
                                let _ = succ_ev.id();
                            }
                        }
                    }

                    // Metadata & in_memory_reports mismatch branches for Failed(Cancelled), Failed(ValidationRejected),
                    // Failed(CapabilityError), CancelAcknowledged, and PatternRef resolved_id/version mismatch!
                    let mut st_f = ExecutionState::new();
                    let mut ctx_f = ContextStore::<u16>::new();
                    let mut env_f = DeterministicEnv::new();
                    if let Ok(c0) = ctx_f.intern(Context::empty())
                        && let Ok(pid_a) = PatternId::try_new("p/a".to_owned())
                        && let Ok(pid_b) = PatternId::try_new("p/b".to_owned())
                    {
                        let mut cat_f = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                        drop(cat_f.register(Pattern::new(pid_a.clone(), PatternVersion::const_new::<1>(), inline_wf.clone())));
                        let mut ap_f = |st: &mut ExecutionState, prod: symbiote_event_log::ProducerId, cmd: Command| -> Option<Accepted<Fact>> {
                            let id = env_f.next_event_id(prod).ok()?;
                            match st.apply_with_contexts_and_persist(Proposal::<Command, ()>::new(id, cmd), &ctx_f, |_| Ok::<(), ()>(())) {
                                Ok(Ok(acc)) => Some(acc),
                                _ => None,
                            }
                        };
                        drop(ap_f(&mut st_f, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                            session: s1, workflow: wf.clone(), initial_context_id: c0, entry_outcome: tag, run_salt: None,
                        }));
                        if let Some(r1) = st_f.view().ready_atomic_transitions().into_iter().next() {
                            drop(ap_f(&mut st_f, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                            }));
                            drop(ap_f(&mut st_f, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                            }));
                            drop(ap_f(&mut st_f, WORKER_PRODUCER, Command::MarkRunning { job: j1 }));
                            if let Some(can_ev) = ap_f(&mut st_f, super::super::COORDINATOR_PRODUCER, Command::RequestCancel { job: j1 }) {
                                drop(ap_f(&mut st_f, WORKER_PRODUCER, Command::AcknowledgeCancel { job: j1, cancel_event: can_ev.id() }));
                                if let Some(can_fail) = ap_f(&mut st_f, WORKER_PRODUCER, Command::ReportFailure { job: j1, reason: FailureKind::Cancelled }) {
                                    let resolve_p = |p: &ExpansionProposal| p.resolve(&cat_f);
                                    let resolve_e = |id: &PatternId, ver: PatternVersion| cat_f.get(id, ver).map(|p| p.workflow().clone());
                                    let derive_f = |job: JobId, cs: &ContextStore<u16>| st_f.derive_effective_input(job, cs);
                                    let em = BTreeMap::new();
                                    let mut er_diff = BTreeMap::new();
                                    drop(er_diff.insert(can_fail.id(), WorkerReport::Started { job: j1 }));
                                    // Wrong cancel_event -> false (reconcile.rs:636:90).
                                    if let Ok(wrong_ce) = EventId::try_new(1, 999) {
                                        let rep_wc = WorkerReport::<u16>::CancelAcknowledged { job: j1, cancel_event: wrong_ce };
                                        prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                            st_f.view(), &|_| None, &resolve_p, &resolve_e, &derive_f, &ctx_f, &em, &em_rep_empty(), &rep_wc
                                        ));
                                    }
                                    // Failed(Cancelled) with mismatched in_memory_reports -> false (reconcile.rs:659:80).
                                    let rep_fc = WorkerReport::<u16>::Failed { job: j1, reason: FailureKind::Cancelled };
                                    prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                        st_f.view(), &|_| None, &resolve_p, &resolve_e, &derive_f, &ctx_f, &em, &er_diff, &rep_fc
                                    ));
                                }
                            }
                        }
                        // ValidationRejected & CapabilityError metadata/in_mem mismatch branches.
                        let mut st_v = ExecutionState::new();
                        drop(ap_f(&mut st_v, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                            session: s1, workflow: wf.clone(), initial_context_id: c0, entry_outcome: tag, run_salt: None,
                        }));
                        if let Some(r1) = st_v.view().ready_atomic_transitions().into_iter().next() {
                            drop(ap_f(&mut st_v, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                            }));
                            drop(ap_f(&mut st_v, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                            }));
                            // ValidationRejected from Submitted (not Running) hits 577:17 false!
                            if let Some(vf_ev) = ap_f(&mut st_v, WORKER_PRODUCER, Command::ReportFailure { job: j1, reason: FailureKind::ValidationRejected }) {
                                let resolve_p = |p: &ExpansionProposal| p.resolve(&cat_f);
                                let resolve_e = |id: &PatternId, ver: PatternVersion| cat_f.get(id, ver).map(|p| p.workflow().clone());
                                let derive_v = |job: JobId, cs: &ContextStore<u16>| st_v.derive_effective_input(job, cs);
                                let em = BTreeMap::new();
                                let rep_s = WorkerReport::<u16>::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None };
                                prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                    st_v.view(), &|_| None, &resolve_p, &resolve_e, &derive_v, &ctx_f, &em, &em_rep_empty(), &rep_s
                                ));
                                let rep_vf = WorkerReport::<u16>::Failed { job: j1, reason: FailureKind::ValidationRejected };
                                let mut er_same = BTreeMap::new();
                                drop(er_same.insert(vf_ev.id(), rep_vf.clone()));
                                let mut er_other = BTreeMap::new();
                                drop(er_other.insert(vf_ev.id(), rep_s));
                                prop_assert!(is_unacknowledged_report_already_persisted_dyn(
                                    st_v.view(), &|_| None, &resolve_p, &resolve_e, &derive_v, &ctx_f, &em, &er_same, &rep_vf
                                ));
                                prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                    st_v.view(), &|_| None, &resolve_p, &resolve_e, &derive_v, &ctx_f, &em, &er_other, &rep_vf
                                ));
                                for bad_meta in [
                                    AcceptedReportMetadata { expansion_identity: Some(ExpansionProposalIdentity::None), ..AcceptedReportMetadata::default() },
                                    AcceptedReportMetadata { succeeded_outcome: Some(tag), ..AcceptedReportMetadata::default() },
                                    AcceptedReportMetadata { report_digest: Some(WorkerReportDigest::from_u128(1)), ..AcceptedReportMetadata::default() },
                                ] {
                                    let mut bm = BTreeMap::new();
                                    drop(bm.insert(vf_ev.id(), bad_meta));
                                    prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                        st_v.view(), &|_| None, &resolve_p, &resolve_e, &derive_v, &ctx_f, &bm, &em_rep_empty(), &rep_vf
                                    ));
                                }
                            }
                        }
                        // CapabilityError metadata/in_mem mismatch branches.
                        let mut st_ce = ExecutionState::new();
                        drop(ap_f(&mut st_ce, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                            session: s1, workflow: wf.clone(), initial_context_id: c0, entry_outcome: tag, run_salt: None,
                        }));
                        if let Some(r1) = st_ce.view().ready_atomic_transitions().into_iter().next() {
                            drop(ap_f(&mut st_ce, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                            }));
                            drop(ap_f(&mut st_ce, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                            }));
                            if let Some(ce_ev) = ap_f(&mut st_ce, WORKER_PRODUCER, Command::ReportFailure { job: j1, reason: FailureKind::CapabilityError }) {
                                let resolve_p = |p: &ExpansionProposal| p.resolve(&cat_f);
                                let resolve_e = |id: &PatternId, ver: PatternVersion| cat_f.get(id, ver).map(|p| p.workflow().clone());
                                let derive_ce = |job: JobId, cs: &ContextStore<u16>| st_ce.derive_effective_input(job, cs);
                                let rep_ce = WorkerReport::<u16>::Failed { job: j1, reason: FailureKind::CapabilityError };
                                let mut er_other = BTreeMap::new();
                                drop(er_other.insert(ce_ev.id(), WorkerReport::Started { job: j1 }));
                                prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                    st_ce.view(), &|_| None, &resolve_p, &resolve_e, &derive_ce, &ctx_f, &BTreeMap::new(), &er_other, &rep_ce
                                ));
                                for bad_meta in [
                                    AcceptedReportMetadata { expansion_identity: Some(ExpansionProposalIdentity::None), ..AcceptedReportMetadata::default() },
                                    AcceptedReportMetadata { succeeded_outcome: Some(tag), ..AcceptedReportMetadata::default() },
                                    AcceptedReportMetadata { report_digest: Some(WorkerReportDigest::from_u128(1)), ..AcceptedReportMetadata::default() },
                                ] {
                                    let mut bm = BTreeMap::new();
                                    drop(bm.insert(ce_ev.id(), bad_meta));
                                    prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                        st_ce.view(), &|_| None, &resolve_p, &resolve_e, &derive_ce, &ctx_f, &bm, &em_rep_empty(), &rep_ce
                                    ));
                                }
                            }
                        }
                        // PatternRef resolved_id mismatch & version mismatch (reconcile.rs:553-554).
                        let mut st_p = ExecutionState::new();
                        drop(ap_f(&mut st_p, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                            session: s1, workflow: wf.clone(), initial_context_id: c0, entry_outcome: tag, run_salt: None,
                        }));
                        if let Some(r1) = st_p.view().ready_atomic_transitions().into_iter().next() {
                            drop(ap_f(&mut st_p, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                            }));
                            drop(ap_f(&mut st_p, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                            }));
                            drop(ap_f(&mut st_p, WORKER_PRODUCER, Command::MarkRunning { job: j1 }));
                            if let Some(sp_ev) = ap_f(&mut st_p, WORKER_PRODUCER, Command::ReportSuccess {
                                job: j1, outcome: tag, output_context_id: c0, proposed_expansion: Some(inline_wf.clone()),
                            }) {
                                let resolve_p = |p: &ExpansionProposal| p.resolve(&cat_f);
                                let resolve_e = |id: &PatternId, ver: PatternVersion| cat_f.get(id, ver).map(|p| p.workflow().clone());
                                let derive_p = |job: JobId, cs: &ContextStore<u16>| st_p.derive_effective_input(job, cs);
                                let mut pm = BTreeMap::new();
                                drop(pm.insert(sp_ev.id(), AcceptedReportMetadata {
                                    resolved_pattern: Some((pid_a.clone(), PatternVersion::const_new::<1>())),
                                    ..AcceptedReportMetadata::default()
                                }));
                                // Different pattern id (pid_b != pid_a) & different version (v2 != v1),
                                // plus Inline proposal when metadata records resolved_pattern (reconcile.rs:543)!
                                let rep_wrong_id = WorkerReport::<u16>::Succeeded {
                                    job: j1, outcome: tag, context_delta: Vec::new(),
                                    expansion: Some(ExpansionProposal::PatternRef { id: pid_b, version: None }),
                                };
                                let rep_wrong_ver = WorkerReport::<u16>::Succeeded {
                                    job: j1, outcome: tag, context_delta: Vec::new(),
                                    expansion: Some(ExpansionProposal::PatternRef { id: pid_a, version: Some(PatternVersion::const_new::<2>()) }),
                                };
                                let rep_inline_mismatch = WorkerReport::<u16>::Succeeded {
                                    job: j1, outcome: tag, context_delta: Vec::new(),
                                    expansion: Some(ExpansionProposal::Inline(inline_wf.clone())),
                                };
                                prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                    st_p.view(), &|_| None, &resolve_p, &resolve_e, &derive_p, &ctx_f, &pm, &em_rep_empty(), &rep_wrong_id
                                ));
                                prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                    st_p.view(), &|_| None, &resolve_p, &resolve_e, &derive_p, &ctx_f, &pm, &em_rep_empty(), &rep_wrong_ver
                                ));
                                prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                    st_p.view(), &|_| None, &resolve_p, &resolve_e, &derive_p, &ctx_f, &pm, &em_rep_empty(), &rep_inline_mismatch
                                ));
                            }
                        }

                        // Remaining reconcile.rs job/reason/evidence mismatch branches (577, 636, 659, 668, 683, 710):
                        let j_other = JobId::const_new::<99>();
                        let resolve_p = |p: &ExpansionProposal| p.resolve(&cat_f);
                        let resolve_e = |id: &PatternId, ver: PatternVersion| cat_f.get(id, ver).map(|p| p.workflow().clone());
                        // (a) 577 & 668: ValidationRejected persisted for j1, queried for j_other (Succeeded & Failed).
                        let derive_v = |job: JobId, cs: &ContextStore<u16>| st_v.derive_effective_input(job, cs);
                        let rep_other_succ = WorkerReport::<u16>::Succeeded { job: j_other, outcome: tag, context_delta: Vec::new(), expansion: None };
                        let rep_other_vr = WorkerReport::<u16>::Failed { job: j_other, reason: FailureKind::ValidationRejected };
                        prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                            st_v.view(), &|_| None, &resolve_p, &resolve_e, &derive_v, &ctx_f, &BTreeMap::new(), &em_rep_empty(), &rep_other_succ
                        ));
                        prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                            st_v.view(), &|_| None, &resolve_p, &resolve_e, &derive_v, &ctx_f, &BTreeMap::new(), &em_rep_empty(), &rep_other_vr
                        ));
                        // (b) 659: JobCancelled persisted for j1, queried for j_other.
                        let derive_f = |job: JobId, cs: &ContextStore<u16>| st_f.derive_effective_input(job, cs);
                        let rep_other_can = WorkerReport::<u16>::Failed { job: j_other, reason: FailureKind::Cancelled };
                        prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                            st_f.view(), &|_| None, &resolve_p, &resolve_e, &derive_f, &ctx_f, &BTreeMap::new(), &em_rep_empty(), &rep_other_can
                        ));
                        // (c) 683: JobFailed(j1, CapabilityError) persisted, queried for (j1, TimedOut) AND (j_other, CapabilityError).
                        let derive_ce = |job: JobId, cs: &ContextStore<u16>| st_ce.derive_effective_input(job, cs);
                        let rep_j1_to = WorkerReport::<u16>::Failed { job: j1, reason: FailureKind::TimedOut };
                        let rep_other_ce = WorkerReport::<u16>::Failed { job: j_other, reason: FailureKind::CapabilityError };
                        prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                            st_ce.view(), &|_| None, &resolve_p, &resolve_e, &derive_ce, &ctx_f, &BTreeMap::new(), &em_rep_empty(), &rep_j1_to
                        ));
                        prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                            st_ce.view(), &|_| None, &resolve_p, &resolve_e, &derive_ce, &ctx_f, &BTreeMap::new(), &em_rep_empty(), &rep_other_ce
                        ));
                        // (d) 636: CancelAcknowledged persisted for j2 while j3 has RequestCancel -> query CancelAcknowledged for j3!
                        if let Some(fork_wf2) = build_two_input_composite_wf() {
                            let mut st_ca = ExecutionState::new();
                            drop(ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                                session: s1, workflow: fork_wf2, initial_context_id: c0, entry_outcome: tag, run_salt: None,
                            }));
                            if let Some(r1) = st_ca.view().ready_atomic_transitions().into_iter().next() {
                                drop(ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                    scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                                }));
                                drop(ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                    job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                                }));
                                drop(ap_f(&mut st_ca, WORKER_PRODUCER, Command::MarkRunning { job: j1 }));
                                drop(ap_f(&mut st_ca, WORKER_PRODUCER, Command::ReportSuccess {
                                    job: j1, outcome: tag, output_context_id: c0, proposed_expansion: None,
                                }));
                                let j2 = JobId::const_new::<2>();
                                let j3 = JobId::const_new::<3>();
                                let readies = st_ca.view().ready_atomic_transitions();
                                if readies.len() >= 2 {
                                    drop(ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                        scope: readies[0].scope, job: j2, transition: readies[0].transition, selected_indices: readies[0].selected_indices.clone(),
                                    }));
                                    drop(ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                        job: j2, deadline_epoch_ms: None, producer_descriptor_id: None,
                                    }));
                                    drop(ap_f(&mut st_ca, WORKER_PRODUCER, Command::MarkRunning { job: j2 }));
                                    drop(ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                        scope: readies[1].scope, job: j3, transition: readies[1].transition, selected_indices: readies[1].selected_indices.clone(),
                                    }));
                                    drop(ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                        job: j3, deadline_epoch_ms: None, producer_descriptor_id: None,
                                    }));
                                    drop(ap_f(&mut st_ca, WORKER_PRODUCER, Command::MarkRunning { job: j3 }));
                                    if let Some(ce2) = ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::RequestCancel { job: j2 })
                                        && let Some(ce3) = ap_f(&mut st_ca, super::super::COORDINATOR_PRODUCER, Command::RequestCancel { job: j3 })
                                    {
                                        drop(ap_f(&mut st_ca, WORKER_PRODUCER, Command::AcknowledgeCancel { job: j2, cancel_event: ce2.id() }));
                                        let derive_ca = |job: JobId, cs: &ContextStore<u16>| st_ca.derive_effective_input(job, cs);
                                        let rep_ca_j3 = WorkerReport::<u16>::CancelAcknowledged { job: j3, cancel_event: ce3.id() };
                                        prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                            st_ca.view(), &|_| None, &resolve_p, &resolve_e, &derive_ca, &ctx_f, &BTreeMap::new(), &em_rep_empty(), &rep_ca_j3
                                        ));
                                    }
                                }
                            }
                        }
                        // (e) 710: RetryEvidenceRecorded for j1, queried with wrong job and wrong evidence.
                        let mut st_re = ExecutionState::new();
                        drop(ap_f(&mut st_re, super::super::COORDINATOR_PRODUCER, Command::StartSession {
                            session: s1, workflow: wf.clone(), initial_context_id: c0, entry_outcome: tag, run_salt: None,
                        }));
                        if let Some(r1) = st_re.view().ready_atomic_transitions().into_iter().next() {
                            drop(ap_f(&mut st_re, super::super::COORDINATOR_PRODUCER, Command::CreateJob {
                                scope: r1.scope, job: j1, transition: r1.transition, selected_indices: r1.selected_indices,
                            }));
                            drop(ap_f(&mut st_re, super::super::COORDINATOR_PRODUCER, Command::SubmitJob {
                                job: j1, deadline_epoch_ms: None, producer_descriptor_id: None,
                            }));
                            drop(ap_f(&mut st_re, WORKER_PRODUCER, Command::MarkInDoubt { job: j1 }));
                            let ev_a = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                            let ev_b = RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<2>());
                            drop(ap_f(&mut st_re, WORKER_PRODUCER, Command::RecordRetryEvidence { job: j1, evidence: ev_a }));
                            let derive_re = |job: JobId, cs: &ContextStore<u16>| st_re.derive_effective_input(job, cs);
                            let rep_re_j = WorkerReport::<u16>::RetryEvidence { job: j_other, evidence: ev_a };
                            let rep_re_e = WorkerReport::<u16>::RetryEvidence { job: j1, evidence: ev_b };
                            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                st_re.view(), &|_| None, &resolve_p, &resolve_e, &derive_re, &ctx_f, &BTreeMap::new(), &em_rep_empty(), &rep_re_j
                            ));
                            prop_assert!(!is_unacknowledged_report_already_persisted_dyn(
                                st_re.view(), &|_| None, &resolve_p, &resolve_e, &derive_re, &ctx_f, &BTreeMap::new(), &em_rep_empty(), &rep_re_e
                            ));
                        }
                    }
                }

                // 2e. Final closure for persisted.rs, commands.rs, and tick.rs error/capacity/branch paths
                //     on our unified FullScriptedStore + FullScriptedWorker<u16> monomorphization!
                {
                    // --- persisted.rs closure ---
                    // (p1) ensure_empty_store_for_fresh_start: fail_load (155:83) & non-empty store (157:20) & apply_and_persist_with_origin fail_load (219:86).
                    let mut c_load = mk(2);
                    c_load.persisted.store_mut().fail_load = true;
                    prop_assert!(c_load.start_session(s1, wf.clone(), Context::empty(), tag).is_err());
                    prop_assert!(c_load.pause_admissions().is_err());
                    let mut c_src = mk(2);
                    prop_assert!(c_src.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    // Calling start_session on non-empty log hits persisted.rs:154:12 false!
                    drop(c_src.start_session(SessionId::const_new::<2>(), wf.clone(), Context::empty(), tag));
                    let non_empty_inner = c_src.store().inner.clone();
                    let mut c_nonempty = mk(2);
                    c_nonempty.persisted.store_mut().inner = non_empty_inner.clone();
                    prop_assert_eq!(
                        c_nonempty.start_session(s1, wf.clone(), Context::empty(), tag),
                        Err(RuntimeError::StoreNotEmpty)
                    );
                    // PreexistingHistoryDetected on FullScriptedStore (persisted.rs:150-151) + rejected-only snapshot (158)!
                    let mut c_pre = mk(2);
                    c_pre.persisted.store_mut().inner = non_empty_inner.clone();
                    drop(c_pre.pause_admissions()); // sets FreshStoreCheck::PreexistingHistoryDetected!
                    prop_assert_eq!(
                        c_pre.start_session(s1, wf.clone(), Context::empty(), tag),
                        Err(RuntimeError::StoreNotEmpty)
                    );
                    if let Ok(snap_v0) = non_empty_inner.load_snapshot()
                        && let Some(fe0) = snap_v0.accepted.first()
                    {
                        let mut c_rejo = mk(2);
                        c_rejo.persisted.store_mut().pre_snapshot = Some(EventLogSnapshot {
                            accepted: Vec::new(),
                            rejected: vec![fe0.id()],
                        });
                        prop_assert_eq!(
                            c_rejo.start_session(s1, wf.clone(), Context::empty(), tag),
                            Err(RuntimeError::StoreNotEmpty)
                        );
                    }
                    // IncompleteContextRecovery on FullScriptedStore (persisted.rs:178)!
                    let st_inc = FullScriptedStore { inner: non_empty_inner.clone(), ..FullScriptedStore::default() };
                    let inc_res = PersistedState::recover(st_inc, &ContextStore::<u16>::new());
                    prop_assert!(matches!(inc_res, Err(RuntimeError::IncompleteContextRecovery(_))), "expected IncompleteContextRecovery");
                    // fail_reject_once on FullScriptedStore (persisted.rs:248-254)!
                    let mut c_rej_err = mk(2);
                    prop_assert!(c_rej_err.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    c_rej_err.persisted.store_mut().fail_reject_once = Some(StoreError::LockHeld);
                    prop_assert_eq!(c_rej_err.resume_admissions(), Err(RuntimeError::Store(StoreError::LockHeld)));
                    // (p2) replay_store: corrupt accepted (174:93), missing ctx + conflicting rejected (175:73),
                    //      valid ctx + conflicting rejected (184:61), and ContextMismatch non-MissingContext KernelError (180:30)!
                    let mut corrupt_log = symbiote_event_log::EventLog::<Fact>::new();
                    if let Ok(bad_ev_id) = EventId::try_new(1, 1)
                        && let Ok(bad_acc) = corrupt_log.admit(
                            Proposal::<Fact, ()>::new(bad_ev_id, Fact::JobRunning { job: j1, causes: Vec::new() }),
                            |_, _| Ok::<(), ()>(()),
                        )
                    {
                        let mut bad_store = FullScriptedStore::default();
                        let _ = bad_store.inner.persist_accepted(&bad_acc);
                        prop_assert!(PersistedState::recover(bad_store, &ContextStore::<u16>::new()).is_err());
                    }
                    if let Ok(snap_valid) = non_empty_inner.load_snapshot()
                        && let Some(first_ev) = snap_valid.accepted.first()
                    {
                        let conflict_snap = EventLogSnapshot {
                            accepted: snap_valid.accepted.clone(),
                            rejected: vec![first_ev.id()],
                        };
                        let st_miss_rej = FullScriptedStore {
                            pre_snapshot: Some(conflict_snap.clone()),
                            ..FullScriptedStore::default()
                        };
                        prop_assert!(PersistedState::recover(st_miss_rej, &ContextStore::<u16>::new()).is_err());
                        let st_ok_rej = FullScriptedStore {
                            pre_snapshot: Some(conflict_snap),
                            ..FullScriptedStore::default()
                        };
                        prop_assert!(PersistedState::recover(st_ok_rej, c_src.contexts()).is_err());
                    }
                    // ContextMismatch during replay_store (180:30): valid CompositeEntered where entry_context_id maps to wrong Context!
                    if let Some(two_cw) = build_two_input_composite_wf() {
                        let mut c_cm2 = mk(2);
                        prop_assert!(c_cm2.start_session(s1, two_cw, Context::empty(), tag).is_ok());
                        for _ in 0..2 {
                            prop_assert!(matches!(c_cm2.tick(), Ok(TickOutcome::Progressed(_))));
                        }
                        c_cm2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                        c_cm2.worker_mut().reports.push_back((
                            WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: Vec::new(), expansion: None },
                            None,
                        ));
                        for _ in 0..6 {
                            prop_assert!(matches!(c_cm2.tick(), Ok(TickOutcome::Progressed(_))));
                        }
                        let j2 = JobId::const_new::<2>();
                        let j3 = JobId::const_new::<3>();
                        c_cm2.worker_mut().reports.push_back((WorkerReport::Started { job: j2 }, None));
                        c_cm2.worker_mut().reports.push_back((
                            WorkerReport::Succeeded { job: j2, outcome: tag, context_delta: vec![11], expansion: None },
                            None,
                        ));
                        c_cm2.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                        c_cm2.worker_mut().reports.push_back((
                            WorkerReport::Succeeded { job: j3, outcome: tag, context_delta: vec![12], expansion: None },
                            None,
                        ));
                        for _ in 0..5 {
                            prop_assert!(matches!(c_cm2.tick(), Ok(TickOutcome::Progressed(_)))); // includes EnterComposite!
                        }
                        // Tamper entry_context_id's context in a cloned ContextStore so replay() passes but replay_with_contexts() fails with ContextMismatch!
                        let mut entries_cm: Vec<(ContextId, Context<u16>)> = c_cm2.contexts().entries();
                        if let Some(last_entry) = entries_cm.last_mut()
                            && let Ok(wrong_ctx) = Context::try_new(vec![999u16])
                        {
                            last_entry.1 = wrong_ctx;
                            if let Ok(bad_ctxs) = ContextStore::from_entries_with_next_id(entries_cm, None) {
                                let cm_store = FullScriptedStore {
                                    inner: c_cm2.store().inner.clone(),
                                    ..FullScriptedStore::default()
                                };
                                let cm_res = PersistedState::recover(cm_store, &bad_ctxs);
                                prop_assert!(matches!(cm_res, Err(RuntimeError::Kernel(_))), "expected ContextMismatch Kernel err");
                            }
                        }
                    }

                    // --- commands.rs + capacity closure ---
                    // (c1) inject_guidance queue full (commands.rs:329), prepare_direct_command wrong worker (338),
                    //      mark_in_doubt Refused (384), pending_reports front (505-506)!
                    let mut c_cmd = mk(2);
                    prop_assert!(c_cmd.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    for i in 0..MAX_PENDING_STEERING_GUIDANCE {
                        if let Ok(g) = SteeringGuidance::try_new(format!("g-{i}")) {
                            prop_assert!(c_cmd.inject_guidance(g).is_ok());
                        }
                    }
                    if let Ok(g_over) = SteeringGuidance::try_new("g-over".to_owned()) {
                        let res_over = c_cmd.inject_guidance(g_over);
                        prop_assert!(
                            matches!(res_over, Err(RuntimeError::Steering(SteeringError::QueueFull { .. }))),
                            "expected QueueFull"
                        );
                    }
                    // Pending report in pending_reports blocks direct commands (commands.rs:505-506).
                    c_cmd.pending_reports.push_back(PendingWorkerReport::new(
                        WorkerReport::Started { job: j1 },
                        None,
                        ReportOrigin::Polled,
                    ));
                    prop_assert_eq!(c_cmd.pause_admissions(), Err(RuntimeError::PendingWorkerReport(j1)));
                    drop(c_cmd.pending_reports.pop_front());
                    // Unacked worker report also blocks direct commands on FailingArtifactStore (commands.rs:505-506)!
                    c_cmd.worker.unacked = Some((WorkerReport::Started { job: j1 }, None));
                    prop_assert_eq!(c_cmd.pause_admissions(), Err(RuntimeError::PendingWorkerReport(j1)));
                    c_cmd.worker.unacked = None;
                    // mark_in_doubt on unknown job -> Refused (commands.rs:384).
                    let mid_unk = c_cmd.mark_in_doubt(JobId::const_new::<99>());
                    prop_assert!(matches!(mid_unk, Err(RuntimeError::Refused { .. })), "expected Refused");
                    // prepare_direct_command & tick verify_or_bind_current_worker Err (commands.rs:329, 338, tick.rs:148).
                    let wrong_binding = SessionBinding::new(
                        SessionId::const_new::<77>(),
                        crate::SessionOriginDigest::from_u128(0xCAFE),
                    );
                    c_cmd.worker.session = WorkerSessionSlot::new();
                    let _ = c_cmd.worker.bind_session(wrong_binding);
                    if let Ok(g_bad) = SteeringGuidance::try_new("g-bad".to_owned()) {
                        prop_assert!(c_cmd.inject_guidance(g_bad).is_err()); // commands.rs:329!
                    }
                    prop_assert!(c_cmd.pause_admissions().is_err());
                    prop_assert!(c_cmd.tick().is_err());

                    // (c2) resolve_in_doubt_cancelled (410, 415, Ok) & mark_in_doubt (owned) & retry_job (owned, 467, 476, Ok)!
                    let mut c_rc = mk(2);
                    prop_assert!(c_rc.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    prop_assert!(matches!(c_rc.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
                    prop_assert!(matches!(c_rc.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1 (owned)
                    // Still owned -> probe_unowned_job Err on mark_in_doubt (382) & resolve_in_doubt_cancelled (410)!
                    prop_assert!(c_rc.mark_in_doubt(j1).is_err());
                    prop_assert!(c_rc.resolve_in_doubt_cancelled(j1).is_err());
                    c_rc.worker.owned_jobs.clear();
                    prop_assert!(c_rc.request_cancel(j1).is_ok());
                    prop_assert!(c_rc.mark_in_doubt(j1).is_ok());
                    // Persist failure during resolve_in_doubt_cancelled (commands.rs:415), then Ok (416-417)!
                    c_rc.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                    prop_assert_eq!(c_rc.resolve_in_doubt_cancelled(j1), Err(RuntimeError::Store(StoreError::LockHeld)));
                    prop_assert!(c_rc.resolve_in_doubt_cancelled(j1).is_ok());

                    // Separate non-cancelled job for record_retry_evidence & retry_job (owned, exhausted env, persist err, Ok)!
                    let mut c_retry = mk(2);
                    prop_assert!(c_retry.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    prop_assert!(matches!(c_retry.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
                    prop_assert!(matches!(c_retry.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1 (owned)
                    prop_assert!(c_retry.record_retry_evidence(
                        j1,
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                    ).is_err()); // owned!
                    c_retry.worker.owned_jobs.clear();
                    prop_assert!(c_retry.mark_in_doubt(j1).is_ok());
                    // Non-cancelled InDoubt -> into_cancelled_in_doubt Err (410:88)!
                    prop_assert!(c_retry.resolve_in_doubt_cancelled(j1).is_err());
                    if let Ok(ev_rec) = c_retry.record_retry_evidence(
                        j1,
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                    ) {
                        // Owned -> probe_unowned_job Err (467:23)!
                        let _ = c_retry.worker.owned_jobs.insert(j1);
                        prop_assert!(c_retry.retry_job(j1, ev_rec.id()).is_err());
                        c_retry.worker.owned_jobs.clear();
                        // Exhausted env -> JobIdExhausted (467:57)!
                        let saved_env = c_retry.env.clone();
                        let mut exh_env = DeterministicEnv::with_initial_ids(
                            JobId::const_new::<9_223_372_036_854_775_807>(),
                            ScopeInstanceId::const_new::<2>(),
                            RevisionId::const_new::<2>(),
                        );
                        let _ = exh_env.next_job_id();
                        c_retry.env = exh_env;
                        prop_assert_eq!(
                            c_retry.retry_job(j1, ev_rec.id()),
                            Err(RuntimeError::Env(EnvError::JobIdExhausted))
                        );
                        c_retry.env = saved_env;
                        // Persist err (476:15), then Ok (477-478)!
                        c_retry.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                        prop_assert_eq!(
                            c_retry.retry_job(j1, ev_rec.id()),
                            Err(RuntimeError::Store(StoreError::LockHeld))
                        );
                        prop_assert!(c_retry.retry_job(j1, ev_rec.id()).is_ok());
                    }

                    // (c3) EventLogCapacityExceeded across commands.rs (485, 523, 532), persisted.rs (265),
                    //      and tick.rs (252, 421, 569, 596, 633)!
                    let mut c_cap1 = mk(2);
                    c_cap1.persisted = PersistedState::with_max_events(
                        FullScriptedStore::default(),
                        symbiote_event_log::EventCapacity::const_new::<1>(),
                    );
                    prop_assert!(c_cap1.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    // log.len() == 1 == max_events!
                    prop_assert_eq!(c_cap1.pause_admissions(), Err(RuntimeError::EventLogCapacityExceeded)); // commands.rs:485
                    prop_assert_eq!(
                        c_cap1.apply_coordinator_command(Command::PauseAdmissions),
                        Err(RuntimeError::EventLogCapacityExceeded)
                    ); // commands.rs:523
                    prop_assert_eq!(c_cap1.tick(), Err(RuntimeError::EventLogCapacityExceeded)); // tick.rs:252 (materialize_ready_atomic)
                    // settle_report ensure_event_log_capacity? (tick.rs:421).
                    c_cap1.pending_reports.push_back(PendingWorkerReport::new(
                        WorkerReport::Started { job: j1 },
                        None,
                        ReportOrigin::Polled,
                    ));
                    prop_assert_eq!(c_cap1.tick(), Err(RuntimeError::EventLogCapacityExceeded)); // tick.rs:421
                    drop(c_cap1.pending_reports.pop_front());
                    // Direct apply_coordinator_command_with_id & admit_worker_command_with_id -> PersistedOutcome::CapacityExceeded (persisted.rs:265, tick.rs:569, 596)!
                    if let Ok(eid_cap) = EventId::try_new(1, 50) {
                        let res_coord_cap = c_cap1.apply_coordinator_command_with_id(eid_cap, Command::PauseAdmissions);
                        prop_assert!(matches!(res_coord_cap, Err((RuntimeError::EventLogCapacityExceeded, _))), "expected CapacityExceeded");
                    }
                    if let Ok(eid_wcap) = EventId::try_new(2, 50) {
                        let p_wcap = PendingWorkerReport::new(WorkerReport::Started { job: j1 }, None, ReportOrigin::Polled);
                        let res_w_cap = c_cap1.admit_worker_command_with_id(&p_wcap, eid_wcap, Command::MarkRunning { job: j1 }, None);
                        prop_assert!(matches!(res_w_cap, Err((RuntimeError::EventLogCapacityExceeded, _))), "expected CapacityExceeded");
                    }
                    // commands.rs:532: accepted.len()==1 < max_events(2), rejected.len()==2 == max_events(2) -> apply_coordinator_command hits PersistedOutcome::CapacityExceeded!
                    let mut c_cap2 = mk(2);
                    c_cap2.persisted = PersistedState::with_max_events(
                        FullScriptedStore::default(),
                        symbiote_event_log::EventCapacity::const_new::<2>(),
                    );
                    prop_assert!(c_cap2.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    for _ in 0..2 {
                        let r_ref = c_cap2.apply_coordinator_command(Command::ResumeAdmissions);
                        prop_assert!(matches!(r_ref, Err(RuntimeError::Refused { .. })), "expected Refused");
                    }
                    prop_assert_eq!(
                        c_cap2.apply_coordinator_command(Command::ResumeAdmissions),
                        Err(RuntimeError::EventLogCapacityExceeded)
                    );
                    // enter_ready_composite ensure_event_log_capacity (633), next_scope_id (637), next_event_id (639),
                    // and RejectCompositeEntry fallback error (667)!
                    if let Some(comp_wf) = build_simple_composite_wf() {
                        let mut c_ccap = mk(2);
                        c_ccap.persisted = PersistedState::with_max_events(
                            FullScriptedStore::default(),
                            symbiote_event_log::EventCapacity::const_new::<1>(),
                        );
                        prop_assert!(c_ccap.start_session(s1, comp_wf.clone(), Context::empty(), tag).is_ok());
                        prop_assert_eq!(c_ccap.tick(), Err(RuntimeError::EventLogCapacityExceeded)); // tick.rs:633

                        let mut c_cenv = mk(2);
                        prop_assert!(c_cenv.start_session(s1, comp_wf.clone(), Context::empty(), tag).is_ok());
                        let saved_cenv = c_cenv.env.clone();
                        let mut exh_sc = DeterministicEnv::with_initial_ids(
                            JobId::const_new::<1>(),
                            ScopeInstanceId::const_new::<9_223_372_036_854_775_807>(),
                            RevisionId::const_new::<2>(),
                        );
                        let _ = exh_sc.next_scope_id();
                        c_cenv.env = exh_sc;
                        prop_assert_eq!(c_cenv.tick(), Err(RuntimeError::Env(EnvError::ScopeIdExhausted))); // tick.rs:637
                        let mut exh_ev = saved_cenv.clone();
                        exh_ev.set_producer_next_seq(super::super::COORDINATOR_PRODUCER, LocalSeq::const_new::<9_223_372_036_854_775_807>());
                        let _ = exh_ev.next_event_id(super::super::COORDINATOR_PRODUCER);
                        c_cenv.env = exh_ev;
                        prop_assert_eq!(
                            c_cenv.tick(),
                            Err(RuntimeError::Env(EnvError::EventSeqExhausted(super::super::COORDINATOR_PRODUCER)))
                        ); // tick.rs:639
                        c_cenv.env = saved_cenv.clone();
                        // Duplicate event_id -> Refused (non-Store error) hits enter_ready_composite line 667!
                        c_cenv.env.set_producer_next_seq(super::super::COORDINATOR_PRODUCER, LocalSeq::const_new::<1>());
                        let dup_comp_res = c_cenv.tick();
                        prop_assert!(matches!(dup_comp_res, Err(RuntimeError::Refused { .. })), "expected Refused on duplicate composite event_id");
                        c_cenv.env = saved_cenv;
                        // Permanent InvalidRecord on EnterComposite AND persistent failure on fallback RejectCompositeEntry (tick.rs:664)!
                        c_cenv.persisted.store_mut().fail_accept_always = Some(StoreError::InvalidRecord(InvalidRecordReason::MetadataOnNonWorkerFact));
                        prop_assert!(c_cenv.tick().is_err());
                    }

                    // --- Remaining tick.rs error & branch paths ---
                    // (t1) tick.rs:155 (pending_dispatch_failure persist err), 149 & 285 (sync_worker_after_mut err),
                    //      190 (next_unowned_recovered_job persist err), 199 & 341 (reconcile_expired_cancel_observed_job persist err),
                    //      203 & 827 (drain_cancelled_session_job persist err & already cancel_requested),
                    //      180:54 (capped late notification flood while Idle & !has_ready_structural_work),
                    //      395 & 418 (drop_report cursor err), 428 (translate_worker_report err),
                    //      430 (pending.ensure_event_id err), 432:20 (refusal_room Full + valid report),
                    //      451 (drop_refused cursor err), 491:91 (DuplicateEvent with different EventId),
                    //      778 (submit_and_dispatch derive_effective_input MissingContext)!
                    let mut c_t = mk(2);
                    prop_assert!(c_t.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    prop_assert!(matches!(c_t.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
                    // 778: submit_and_dispatch with MissingContext (temporarily swap empty contexts directly)!
                    let saved_ctxs_t = core::mem::replace(&mut c_t.contexts, ContextStore::new());
                    prop_assert!(matches!(c_t.submit_and_dispatch(j1), Err(RuntimeError::Kernel(_))));
                    c_t.contexts = saved_ctxs_t;
                    c_t.worker.deadline_ms = Some(EpochMillis::from_millis(2_000));
                    // 805:11: submit_and_dispatch SubmitJob persist error!
                    c_t.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                    prop_assert_eq!(c_t.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                    prop_assert!(matches!(c_t.tick(), Ok(TickOutcome::Progressed(_)))); // SubmitJob j1
                    // 155: pending_dispatch_failure + fail_accept_once -> MarkInDoubt err.
                    c_t.pending_dispatch_failure = Some(j1);
                    c_t.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                    prop_assert_eq!(c_t.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                    c_t.pending_dispatch_failure = None;
                    // 430: settle_report ensure_event_id Err (exhaust WORKER_PRODUCER LocalSeq).
                    let saved_t_env = c_t.env.clone();
                    let mut exh_w_env = saved_t_env.clone();
                    exh_w_env.set_producer_next_seq(WORKER_PRODUCER, LocalSeq::const_new::<9_223_372_036_854_775_807>());
                    let _ = exh_w_env.next_event_id(WORKER_PRODUCER);
                    c_t.env = exh_w_env;
                    c_t.pending_reports.push_back(PendingWorkerReport::new(
                        WorkerReport::Started { job: j1 },
                        None,
                        ReportOrigin::Polled,
                    ));
                    prop_assert_eq!(
                        c_t.tick(),
                        Err(RuntimeError::Env(EnvError::EventSeqExhausted(WORKER_PRODUCER)))
                    );
                    c_t.env = saved_t_env;
                    // 491:91: DuplicateEvent with DIFFERENT event_id leaves pending.event_id intact!
                    if let Ok(other_eid) = EventId::try_new(99, 99) {
                        c_t.persisted.store_mut().fail_accept_once = Some(StoreError::DuplicateEvent(other_eid));
                        prop_assert_eq!(c_t.tick(), Err(RuntimeError::Store(StoreError::DuplicateEvent(other_eid))));
                    }
                    // 432:20 & 451: fill refusal room for j1 -> test drop_refused cursor err (451), then admit VALID Started (432:20 false)!
                    drop(c_t.pending_reports.pop_front());
                    for _ in 0..crate::MAX_STORED_REFUSALS_PER_JOB {
                        c_t.worker_mut().reports.push_back((WorkerReport::Reconciled { job: j1 }, None));
                        let r_t = c_t.tick();
                        prop_assert!(matches!(r_t, Ok(TickOutcome::ReportRefused { .. })), "expected ReportRefused");
                    }
                    // Refusal room is now Full! Invalid report with seq + fail_cursor -> drop_refused err (tick.rs:451).
                    c_t.pending_reports.push_back(PendingWorkerReport::new(
                        WorkerReport::Reconciled { job: j1 },
                        Some(seq1),
                        ReportOrigin::Polled,
                    ));
                    c_t.persisted.store_mut().fail_cursor = true;
                    prop_assert!(c_t.tick().is_err());
                    c_t.persisted.store_mut().fail_cursor = false;
                    drop(c_t.pending_reports.pop_front());
                    // Refusal room is STILL Full! Valid Started report has persisted.refusal == None (tick.rs:432:20 false) -> admitted!
                    c_t.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                    prop_assert!(matches!(c_t.tick(), Ok(TickOutcome::Progressed(_)))); // j1 Running!
                    // 428: settle_report translate_worker_report Err (context_sink.fail_persist)!
                    c_t.context_sink.fail_persist = Some(StoreError::LockHeld);
                    c_t.worker_mut().reports.push_back((
                        WorkerReport::Succeeded { job: j1, outcome: tag, context_delta: vec![42], expansion: None },
                        None,
                    ));
                    prop_assert_eq!(c_t.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                    c_t.context_sink.fail_persist = None;
                    drop(c_t.pending_reports.pop_front());
                    c_t.worker_mut().unacked = None;
                    // 827:60 & 203: request_cancel(j1) first so rec.is_cancel_requested() is TRUE, then cancel_session(s1)!
                    prop_assert!(c_t.request_cancel(j1).is_ok());
                    prop_assert!(c_t.cancel_session(s1).is_ok());
                    // j1 is Running with cancel already requested -> next_cancelled_session_job_action skips it (tick.rs:827:60)!
                    prop_assert!(matches!(c_t.tick(), Ok(TickOutcome::Blocked(_))));
                    // 199 & 341: AcknowledgeCancel + advance clock past deadline (2_000) + fail_accept_once -> reconcile_expired_cancel_observed_job Err!
                    if let Some(ce_t) = c_t.persisted.view().cancel_requested_event(j1) {
                        c_t.worker_mut().now_ms = Some(EpochMillis::from_millis(1_000));
                        c_t.worker_mut().reports.push_back((
                            WorkerReport::CancelAcknowledged { job: j1, cancel_event: ce_t },
                            None,
                        ));
                        prop_assert!(matches!(c_t.tick(), Ok(TickOutcome::Progressed(_))));
                        c_t.worker_mut().now_ms = Some(EpochMillis::from_millis(2_500));
                        c_t.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                        prop_assert_eq!(c_t.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                        // Now let it time out cleanly -> j1 is Failed (terminal), session has no ready structural work (Idle)!
                        prop_assert!(matches!(c_t.tick(), Ok(TickOutcome::Progressed(_))));
                    }
                    // 180:54, 395 & 418, 149 & 285: fill late notifications on terminal j1 (session Idle & !has_ready_structural_work)!
                    for _ in 0..MAX_LATE_NOTIFICATIONS_PER_JOB {
                        c_t.worker_mut().reports.push_back((
                            WorkerReport::LateNotification { job: j1, detail: "idle-fill".to_owned() },
                            None,
                        ));
                        prop_assert!(matches!(c_t.tick(), Ok(TickOutcome::Progressed(_))));
                    }
                    // 395 & 418: drop_report cursor err!
                    c_t.pending_reports.push_back(PendingWorkerReport::new(
                        WorkerReport::LateNotification { job: j1, detail: "drop-err".to_owned() },
                        Some(seq1),
                        ReportOrigin::Polled,
                    ));
                    c_t.persisted.store_mut().fail_cursor = true;
                    prop_assert!(c_t.tick().is_err());
                    c_t.persisted.store_mut().fail_cursor = false;
                    drop(c_t.pending_reports.pop_front());
                    // 149 & 285: sync_worker_after_mut err via worker_mut() setting worker_sync = Due + unacked capped seq + fail_cursor!
                    c_t.worker_mut().unacked = Some((
                        WorkerReport::LateNotification { job: j1, detail: "sync-err".to_owned() },
                        Some(seq1),
                    ));
                    c_t.persisted.store_mut().fail_cursor = true;
                    prop_assert!(c_t.tick().is_err());
                    c_t.persisted.store_mut().fail_cursor = false;
                    c_t.worker_mut().unacked = None;
                    // 180:54 false: flood capped late notifications while diagnosis==Idle & !has_ready_structural_work!
                    for _ in 0..=MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                        c_t.worker_mut().reports.push_back((
                            WorkerReport::LateNotification { job: j1, detail: "idle-flood".to_owned() },
                            None,
                        ));
                    }
                    prop_assert_eq!(c_t.tick(), Ok(TickOutcome::Idle));

                    // 190 (next_unowned_recovered_job persist err) & 203 (drain_cancelled_session_job persist err):
                    let mut c_orph = mk(2);
                    prop_assert!(c_orph.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    prop_assert!(matches!(c_orph.tick(), Ok(TickOutcome::Progressed(_)))); // CreateJob j1
                    // 203: cancel_session while j1 is Created -> drain_cancelled_session_job tries ReportFailure(Cancelled) -> fail_accept_once!
                    prop_assert!(c_orph.cancel_session(s1).is_ok());
                    c_orph.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                    prop_assert_eq!(c_orph.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                    // 190: recover an in-flight job with an unowning worker, then fail_accept_once on MarkInDoubt!
                    let mut c_unown = mk(2);
                    prop_assert!(c_unown.start_session(s1, wf.clone(), Context::empty(), tag).is_ok());
                    prop_assert!(matches!(c_unown.tick(), Ok(TickOutcome::Progressed(_))));
                    prop_assert!(matches!(c_unown.tick(), Ok(TickOutcome::Progressed(_)))); // Submitted j1
                    if let Ok(rec_base) = Coordinator::try_recover_with_context_sink(
                        FullScriptedStore { inner: c_unown.store().inner.clone(), ..FullScriptedStore::default() },
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        FullScriptedWorker::<u16>::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        c_unown.contexts().clone(),
                        FaultContextSink::<u16>::default(),
                    ) {
                        let mut rec_unown = rec_base.with_artifact_store(FailingArtifactStore::default());
                        rec_unown.persisted.store_mut().fail_accept_once = Some(StoreError::LockHeld);
                        prop_assert_eq!(rec_unown.tick(), Err(RuntimeError::Store(StoreError::LockHeld)));
                        // Now let unowned recovered job progress -> JobInDoubt (tick.rs:194, 196)!
                        prop_assert!(matches!(rec_unown.tick(), Ok(TickOutcome::Progressed(_))));
                    }
                    // Also recover an unowned CancelObserved job -> JobCancelled (tick.rs:191-192)!
                    c_unown.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                    prop_assert!(matches!(c_unown.tick(), Ok(TickOutcome::Progressed(_)))); // Running
                    if let Ok(ce_u) = c_unown.request_cancel(j1) {
                        c_unown.worker_mut().reports.push_back((
                            WorkerReport::CancelAcknowledged { job: j1, cancel_event: ce_u.id() },
                            None,
                        ));
                        prop_assert!(matches!(c_unown.tick(), Ok(TickOutcome::Progressed(_)))); // CancelObserved
                    }
                    if let Ok(rec_can_base) = Coordinator::try_recover_with_context_sink(
                        FullScriptedStore { inner: c_unown.store().inner.clone(), ..FullScriptedStore::default() },
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        FullScriptedWorker::<u16>::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        c_unown.contexts().clone(),
                        FaultContextSink::<u16>::default(),
                    ) {
                        let mut rec_can = rec_can_base.with_artifact_store(FailingArtifactStore::default());
                        prop_assert!(matches!(rec_can.tick(), Ok(TickOutcome::Progressed(_)))); // JobCancelled (tick.rs:192)!
                    }
                    // 827:60 (JobPhase::Submitted branch of OR-pattern guard !rec.is_cancel_requested()):
                    // cancel_session while j1 is Submitted -> first tick requests cancel (true), second tick skips it (false)!
                    let mut c_sub_can = mk(2);
                    prop_assert!(c_sub_can.start_session(s1, wf, Context::empty(), tag).is_ok());
                    prop_assert!(matches!(c_sub_can.tick(), Ok(TickOutcome::Progressed(_)))); // Created j1
                    prop_assert!(matches!(c_sub_can.tick(), Ok(TickOutcome::Progressed(_)))); // Submitted j1
                    prop_assert!(c_sub_can.cancel_session(s1).is_ok());
                    prop_assert!(matches!(c_sub_can.tick(), Ok(TickOutcome::Progressed(_)))); // Submitted + !cancel_requested -> RequestCancel!
                    prop_assert!(matches!(c_sub_can.tick(), Ok(TickOutcome::Blocked(_)))); // Submitted + cancel_requested -> skipped!
                }
            }
        }
    }

    fn em_rep_empty() -> BTreeMap<EventId, WorkerReport<u16>> {
        BTreeMap::new()
    }
}
