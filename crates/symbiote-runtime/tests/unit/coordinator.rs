use std::collections::{BTreeMap, BTreeSet, VecDeque};

use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, composite_step,
    sequence,
};
use symbiote_context::{Context, ContextError, ContextStore, MAX_CONTEXT_ITEMS};
use symbiote_event_log::{EventId, Refusal};
use symbiote_kernel::{
    CapabilityId, CompositeEntryRejectionReason, Fact, FailureKind, JobId, JobPhase, JobRecord,
    KernelError, KernelToken, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId, ScopeInstanceId,
    SessionId, UnmatchedDataToken,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_scheduler::{
    AdmissionCount, BlockedCounts, Capacity, CausalFifoRanker, CreatedJobCount, SchedulerPolicy,
};

use super::{
    COORDINATOR_PRODUCER, Coordinator, ReportRefusalReason, RuntimeError, TickOutcome,
    WORKER_PRODUCER,
};
use crate::domain::{
    SessionBinding, SessionOriginDigest, TickKind, TickMode, WorkerJobOwnership,
    WorkerSessionError, WorkerSessionSlot,
};
use crate::env::{DeterministicEnv, EnvError};
use crate::event_store::{EventLogSnapshot, EventLogStore, InMemoryEventLogStore, StoreError};
use crate::worker::{DispatchedJob, ExpansionProposal, WorkerError, WorkerPort, WorkerReport};

macro_rules! impl_unit_stateless_worker_tail {
    ($item:ty) => {
        fn poll_durable_report(&mut self) -> Option<WorkerReport<$item>> {
            self.poll_report()
        }
        fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<$item>> {
            None
        }
        fn acknowledge_report(&mut self, _job: JobId) {}
        fn unacknowledged_report(&self) -> Option<WorkerReport<$item>> {
            None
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
            None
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
        fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
            Ok(())
        }
        fn session_initial_context(&self) -> Option<&Context<$item>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<$item>,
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
            initial_context: &Context<$item>,
        ) -> Result<(), WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }
        fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: crate::JobReportCursor) {}
        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[crate::SteeringGuidance],
        ) {
        }
    };
}

macro_rules! impl_unit_retaining_worker_tail {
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
            expected: SessionBinding,
        ) -> Result<(), WorkerSessionError> {
            crate::verify_worker_session_binding(
                self.session_binding(),
                self.retention_state(),
                expected,
            )
        }
        fn session_initial_context(&self) -> Option<&Context<$item>> {
            None
        }
        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<$item>,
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
            initial_context: &Context<$item>,
        ) -> Result<(), WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }
        fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: crate::JobReportCursor) {}
        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[crate::SteeringGuidance],
        ) {
        }
    };
}

#[derive(Debug, Default)]
struct MockWorker {
    dispatched: Vec<DispatchedJob<String>>,
    cancelled: Vec<JobId>,
    reports: VecDeque<WorkerReport<String>>,
    reject_dispatch: Option<String>,
}

impl WorkerPort<String> for MockWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        if let Some(reason) = &self.reject_dispatch {
            return Err(WorkerError::DispatchRejected(reason.clone()));
        }
        self.dispatched.push(job);
        Ok(())
    }

    fn send_cancel(&mut self, job: JobId, _signal: crate::CancelSignal) {
        self.cancelled.push(job);
    }

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.reports.pop_front()
    }

    impl_unit_stateless_worker_tail!(String);
}

type TestCoord = Coordinator<
    String,
    InMemoryEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    MockWorker,
    DeterministicEnv,
    CausalFifoRanker,
>;

fn make_coordinator(capacity: usize) -> TestCoord {
    let cap_res = Capacity::try_from_usize(capacity);
    assert!(cap_res.is_some(), "invalid test Capacity({capacity})");
    let cap = cap_res.unwrap_or(Capacity::const_new::<4>());
    Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        MockWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(cap, CausalFifoRanker),
        ContextStore::new(),
    )
}

fn control_only_composite_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    sequence(vec![CapabilityId::const_new::<2>()])
        .ok()
        .and_then(|child| {
            Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::control(p1, None)],
                vec![p2],
                child,
            )
            .ok()
        })
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
}

mod runtime_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let checked = EventId::try_new(1, 1).ok().map(|eid| {
            let cases = [
                RuntimeError::Store(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                }),
                RuntimeError::Worker(WorkerError::DispatchRejected("busy".to_owned())),
                RuntimeError::Env(EnvError::JobIdExhausted),
                RuntimeError::Kernel(KernelError::SessionNotStarted),
                RuntimeError::Refused {
                    id: eid,
                    refusal: Refusal::DomainRejected(KernelError::SessionNotStarted),
                },
                RuntimeError::Context(ContextError::LimitExceeded),
                RuntimeError::SnapshotConflict(eid),
                RuntimeError::IncompleteContextRecovery(
                    symbiote_context::ContextId::const_new::<1>(),
                ),
                RuntimeError::EventLogCapacityExceeded,
                RuntimeError::PendingDispatchFailure(JobId::const_new::<1>()),
                RuntimeError::PendingWorkerReport(JobId::const_new::<2>()),
                RuntimeError::WorkerStillOwnsJob(JobId::const_new::<3>()),
                RuntimeError::WorkerSessionMismatch {
                    expected: Some(SessionBinding::new(
                        SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"expected"),
                    )),
                    actual: SessionBinding::new(
                        SessionId::const_new::<2>(),
                        SessionOriginDigest::from_bytes(b"actual"),
                    ),
                },
                RuntimeError::WorkerSessionMismatch {
                    expected: None,
                    actual: SessionBinding::new(
                        SessionId::const_new::<2>(),
                        SessionOriginDigest::from_bytes(b"actual"),
                    ),
                },
                RuntimeError::DirtyUnboundWorker {
                    expected: Some(SessionBinding::new(
                        SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"expected"),
                    )),
                },
                RuntimeError::DirtyUnboundWorker { expected: None },
                RuntimeError::StoreNotEmpty,
                RuntimeError::CancelTerminalOverdue(JobId::const_new::<4>()),
                RuntimeError::Artifact(
                    crate::artifact_store::ArtifactStoreError::PayloadTooLarge {
                        size: 10,
                        max_bytes: 5,
                    },
                ),
            ];
            for err in cases {
                assert_eq!(err.clone(), err);
                assert_ne!(format!("{err:?}"), "");
                assert_ne!(err.to_string(), "");
            }
        });
        assert_eq!(checked, Some(()));
    }
}

mod tick_outcome {
    use super::*;

    #[test]
    fn kind_maps_all_six_variants() {
        let mut coord = make_coordinator(2);
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.zip(EventId::try_new(2, 1).ok()).map(|(wf, eid)| {
            let started = coord.start_session(
                SessionId::const_new::<1>(),
                wf,
                Context::empty(),
                GuardTag::const_new::<1>(),
            );
            assert_eq!(
                started.map(|acc| {
                    let out = TickOutcome::Progressed(acc);
                    assert_eq!(out.clone(), out);
                    out.kind()
                }),
                Ok(TickKind::Progressed)
            );
            let refused = TickOutcome::ReportRefused {
                id: eid,
                reason: ReportRefusalReason::DomainRejected(KernelError::SessionNotStarted),
            };
            assert_eq!(refused.clone(), refused);
            assert_eq!(refused.kind(), TickKind::ReportRefused);
            let dropped_other = TickOutcome::ReportDropped {
                job: JobId::const_new::<1>(),
                cause: crate::ReportDropCause::NumberUsed {
                    seq: crate::JobReportSeq::INITIAL,
                    other_recorded: true,
                },
            };
            assert_eq!(dropped_other.clone(), dropped_other);
            assert_eq!(dropped_other.kind(), TickKind::ReportDropped);
            assert!(
                crate::ReportDropCause::NumberUsed {
                    seq: crate::JobReportSeq::INITIAL,
                    other_recorded: true,
                }
                .to_string()
                .contains("sequence number 1")
            );
            assert!(
                crate::ReportDropCause::NumberUsed {
                    seq: crate::JobReportSeq::INITIAL,
                    other_recorded: false,
                }
                .to_string()
                .contains("cannot identify")
            );
            assert!(
                crate::ReportDropCause::RefusalNotStored {
                    limit: crate::RefusalLimit::Job,
                    reason: ReportRefusalReason::DomainRejected(KernelError::SessionNotStarted),
                }
                .to_string()
                .contains("32 stored refusals")
            );
            assert!(
                crate::ReportDropCause::RefusalNotStored {
                    limit: crate::RefusalLimit::Log,
                    reason: ReportRefusalReason::DomainRejected(KernelError::SessionNotStarted),
                }
                .to_string()
                .contains("log has no room")
            );
            let completed = TickOutcome::Completed(Vec::new());
            assert_eq!(completed.clone(), completed);
            assert_eq!(completed.kind(), TickKind::Completed);
            let blocked_counts = BlockedCounts::try_new(
                AdmissionCount::const_new::<1>(),
                CreatedJobCount::const_new::<0>(),
            );
            assert!(blocked_counts.is_ok());
            if let Ok(counts) = blocked_counts {
                let blocked = TickOutcome::Blocked(counts);
                assert_eq!(blocked.clone(), blocked);
                assert_eq!(blocked.kind(), TickKind::Blocked);
            }
            let stuck = TickOutcome::Stuck(vec![UnmatchedDataToken {
                session_id: SessionId::const_new::<1>(),
                scope: ROOT_SCOPE_ID,
                place: PlaceId::const_new::<1>(),
                token_index: 0,
                token: KernelToken::new(
                    eid,
                    symbiote_context::ContextId::const_new::<1>(),
                    GuardTag::const_new::<1>(),
                ),
            }]);
            assert_eq!(stuck.clone(), stuck);
            assert_eq!(stuck.kind(), TickKind::Stuck);
            assert_eq!(TickOutcome::Idle.clone(), TickOutcome::Idle);
            assert_eq!(TickOutcome::Idle.kind(), TickKind::Idle);
        });
        assert_eq!(checked, Some(()));
    }
}

#[path = "coordinator/core.rs"]
pub(in crate::coordinator) mod coordinator;

mod steering_error {
    use super::super::{MAX_PENDING_STEERING_GUIDANCE, SteeringError};

    mod fmt {
        use super::*;

        #[test]
        fn formats_queue_full_error_deterministically() {
            let err = SteeringError::QueueFull { max: MAX_PENDING_STEERING_GUIDANCE };
            assert!(err.to_string().contains(&MAX_PENDING_STEERING_GUIDANCE.to_string()));
        }
    }
}

#[path = "coordinator/multi_session.rs"]
mod multi_session_coordinator;
