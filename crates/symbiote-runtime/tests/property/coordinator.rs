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
                    crate::CancelSignal::FenceRetired => self.bare_cancels.push(job),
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
