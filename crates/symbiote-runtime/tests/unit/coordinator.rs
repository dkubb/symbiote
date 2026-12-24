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

pub(in crate::coordinator) mod coordinator {
    use super::*;

    #[test]
    fn executes_atomic_sequence_and_exposes_accessors() {
        assert_eq!(COORDINATOR_PRODUCER.as_u16(), 1);
        assert_eq!(WORKER_PRODUCER.as_u16(), 2);

        let mut coord = make_coordinator(2);
        assert_ne!(format!("{coord:?}"), "");
        assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        assert_eq!(coord.policy().capacity(), Capacity::const_new::<2>());
        assert!(coord.store().is_empty());
        assert_eq!(coord.worker().dispatched.len(), 0);
        assert!(coord.contexts().is_empty());

        let checked =
            sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                .ok()
                .zip(Context::try_new(vec!["init".to_owned()]).ok())
                .map(|(wf, init_ctx)| {
                    let tag = GuardTag::const_new::<1>();
                    assert!(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx, tag)
                            .is_ok()
                    );
                    // Duplicate start_session is refused and rejected ID is persisted.
                    assert_eq!(
                        coord
                            .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag,)
                            .err()
                            .map(|err| err.to_string().contains("session has already started")),
                        Some(true)
                    );
                    assert_eq!(coord.store().rejected_reasons().len(), 1);

                    // Tick 1: CreateJob(1), Tick 2: SubmitJob(1) + dispatch.
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.worker().dispatched.len(), 1);
                    assert_eq!(
                        coord.tick().ok(),
                        BlockedCounts::try_new(
                            AdmissionCount::const_new::<1>(),
                            CreatedJobCount::const_new::<0>(),
                        )
                        .ok()
                        .map(TickOutcome::Blocked)
                    );

                    // Worker finishes job 1 with context_delta.
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        context_delta: vec!["step1".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    // Job 2 created and dispatched with accumulated context ["init", "step1"].
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(
                        coord.worker().dispatched[1].input.context().items(),
                        &["init".to_owned(), "step1".to_owned()]
                    );

                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: JobId::const_new::<2>(),
                        outcome: tag,
                        context_delta: vec!["step2".to_owned()],
                        expansion: None,
                    });
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                    let done = coord.tick();
                    assert_eq!(done.as_ref().map(TickOutcome::kind), Ok(TickKind::Completed));
                    let final_ctx = coord
                        .view()
                        .root_exit_tokens()
                        .first()
                        .and_then(|t| coord.contexts().get(*t.data()));
                    assert_eq!(
                        final_ctx.map(Context::items),
                        Some(&["init".to_owned(), "step1".to_owned(), "step2".to_owned()][..])
                    );
                });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn handles_composite_control_only_nested_and_post_splice_entries() {
        // Part A: control-only composite entry yields empty child context.
        let checked_ctrl = control_only_composite_workflow()
            .zip(Context::try_new(vec!["ignored".to_owned()]).ok())
            .map(|(wf, ctx)| {
                let mut coord = make_coordinator(2);
                let tag = GuardTag::const_new::<1>();
                assert!(coord.start_session(SessionId::const_new::<1>(), wf, ctx, tag).is_ok());
                // EnterComposite -> CreateJob -> SubmitJob.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(coord.worker().dispatched[0].input.context().is_empty());
            });
        assert_eq!(checked_ctrl, Some(()));

        // Part B: splice introducing a nested composite transition, then enter & exit both scopes.
        let inner = sequence(vec![CapabilityId::const_new::<3>()]).ok();
        let comp = inner.and_then(|c| composite_step(c).ok());
        let outer_comp = comp.and_then(|c| composite_step(c).ok());
        let root = sequence(vec![CapabilityId::const_new::<1>()]).ok();

        let checked_nested = root.zip(outer_comp).map(|(root_wf, splice_wf)| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord
                    .start_session(SessionId::const_new::<1>(), root_wf, Context::empty(), tag,)
                    .is_ok()
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: vec!["spliced".to_owned()],
                expansion: Some(ExpansionProposal::Inline(splice_wf)),
            });
            // Started, Succeeded, AdmitSplice, EnterComposite(outer), EnterComposite(inner), CreateJob, SubmitJob.
            for _ in 0..7 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            assert_eq!(coord.view().scope_rollup().len(), 3);
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<2>(),
                outcome: tag,
                context_delta: vec!["leaf".to_owned()],
                expansion: None,
            });
            // Started, Succeeded, ExitComposite(inner), ExitComposite(outer).
            for _ in 0..4 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        });
        assert_eq!(checked_nested, Some(()));
    }

    #[test]
    fn handles_missing_pattern_ref_context_overflow_unknown_job_and_dispatch_error() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let missing_id = PatternId::try_new("core/absent".to_owned()).ok();
        let checked = wf.zip(missing_id).map(|(wf, missing_id)| {
            let tag = GuardTag::const_new::<1>();

            // 1. Unknown job report is refused cleanly.
            let mut c1 = make_coordinator(2);
            assert!(
                c1.start_session(SessionId::const_new::<1>(), wf.clone(), Context::empty(), tag,)
                    .is_ok()
            );
            c1.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<99>(),
                outcome: tag,
                context_delta: Vec::new(),
                expansion: None,
            });
            assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

            // 2. Missing PatternRef fails job with ValidationRejected.
            assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            c1.worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            c1.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: Vec::new(),
                expansion: Some(ExpansionProposal::PatternRef { id: missing_id, version: None }),
            });
            assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                c1.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
                Some(JobPhase::Failed)
            );
            assert_eq!(
                c1.view()
                    .event_log()
                    .accepted()
                    .last()
                    .map(|ev| { format!("{:?}", ev.payload()).contains("ValidationRejected") }),
                Some(true)
            );

            // 3. Context overflow on context_delta fails job with ValidationRejected.
            let mut c2 = make_coordinator(2);
            assert!(
                c2.start_session(SessionId::const_new::<2>(), wf.clone(), Context::empty(), tag,)
                    .is_ok()
            );
            assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            c2.worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            c2.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                expansion: None,
            });
            assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                c2.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
                Some(JobPhase::Failed)
            );

            // 4. Worker dispatch rejection propagates RuntimeError::Worker.
            let mut c3 = make_coordinator(2);
            c3.worker_mut().reject_dispatch = Some("offline".to_owned());
            assert!(
                c3.start_session(SessionId::const_new::<3>(), wf, Context::empty(), tag).is_ok()
            );
            assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                c3.tick(),
                Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn handles_cancel_indoubt_retry_late_notification_and_stuck() {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let stuck_wf = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, Some(GuardTag::const_new::<9>()))],
            vec![p2],
            CapabilityId::const_new::<1>(),
        )
        .ok()
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());

        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.zip(stuck_wf).map(|(wf, stuck_wf)| {
            let tag = GuardTag::const_new::<1>();

            // Stuck check.
            let mut stuck_coord = make_coordinator(2);
            assert!(
                stuck_coord
                    .start_session(SessionId::const_new::<1>(), stuck_wf, Context::empty(), tag)
                    .is_ok()
            );
            assert_eq!(stuck_coord.tick().map(|o| o.kind()), Ok(TickKind::Stuck));

            // Cancel race + InDoubt + Reconciled + Retry + LateNotification.
            let mut coord = make_coordinator(2);
            assert!(
                coord.start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag).is_ok()
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j1 = JobId::const_new::<1>();
            coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
            coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
                job: j1,
                evidence: RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<5>()),
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let ev_id =
                coord.view().event_log().accepted().last().map(symbiote_event_log::Accepted::id);
            assert_eq!(ev_id.map(|id| coord.retry_job(j1, id).is_ok()), Some(true));
            coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                job: j1,
                detail: "predecessor resurfaced".to_owned(),
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().late_notifications(j1).len(), 1);

            // Replacement job 2 submits, goes InDoubt, reconciles, receives cancel, refuses success, cancels.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j2 = JobId::const_new::<2>();
            coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j2 });
            coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j2 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let cancel_ev = coord.request_cancel(j2).ok().map(|a| a.id());
            assert!(cancel_ev.is_some());
            // Prior worker_mut() syncs fenced superseded retried j1 before j2 cancellation.
            assert_eq!(coord.worker().cancelled, vec![j1, j1, j2]);
            if let Some(cancel_event) = cancel_ev {
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::CancelAcknowledged { job: j2, cancel_event });
            }
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: None,
            });
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Failed { job: j2, reason: FailureKind::Cancelled });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Cancelled));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn recover_detects_snapshot_conflict_and_restores_rejected_ids() {
        struct ConflictStore {
            snapshot: EventLogSnapshot,
        }
        impl EventLogStore for ConflictStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                Ok(self.snapshot.clone())
            }
            fn persist_accepted(
                &mut self,
                _event: &symbiote_event_log::Accepted<Fact>,
            ) -> Result<(), StoreError> {
                Ok(())
            }
            fn persist_rejected(&mut self, _id: EventId, _reason: &str) -> Result<(), StoreError> {
                Ok(())
            }
        }

        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.map(|wf| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            let started =
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag);
            let checked_conflict = started.ok().map(|acc| {
                let mut conflict = ConflictStore {
                    snapshot: EventLogSnapshot {
                        accepted: vec![acc.clone()],
                        rejected: vec![acc.id()],
                    },
                };
                assert_eq!(conflict.persist_accepted(&acc), Ok(()));
                assert_eq!(conflict.persist_rejected(acc.id(), "noop"), Ok(()));
                let res = Coordinator::recover(
                    conflict,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(res.err(), Some(RuntimeError::SnapshotConflict(acc.id())));
            });
            assert_eq!(checked_conflict, Some(()));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn resolves_pattern_ref_expansion_and_recovers_mid_flight() {
        let mut catalog = InMemoryPatternCatalog::new();
        let pid = PatternId::try_new("core/follow_up".to_owned()).ok();
        let root_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let pat_wf = sequence(vec![CapabilityId::const_new::<2>()]).ok();

        let checked = pid.zip(root_wf).zip(pat_wf).map(|((pid, root_wf), pat_wf)| {
            assert_eq!(
                catalog.register(Pattern::new(
                    pid.clone(),
                    PatternVersion::const_new::<1>(),
                    pat_wf,
                )),
                Ok(())
            );
            let tag = GuardTag::const_new::<1>();
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                catalog.clone(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert!(
                coord
                    .start_session(SessionId::const_new::<1>(), root_wf, Context::empty(), tag,)
                    .is_ok()
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: JobId::const_new::<1>(),
                outcome: tag,
                context_delta: vec!["a".to_owned()],
                expansion: Some(ExpansionProposal::PatternRef {
                    id: pid,
                    version: Some(PatternVersion::const_new::<1>()),
                }),
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            // Also record one refused worker report before crash.
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

            // Crash and recover from persisted EventLogStore + ContextStore!
            let persisted_store = coord.store().clone();
            let persisted_contexts = coord.contexts().clone();
            let recovered = Coordinator::recover(
                persisted_store,
                catalog,
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                persisted_contexts,
            );
            let recovered_done = recovered.ok().map(|mut coord2| {
                assert_eq!(coord2.view().event_log().rejected().len(), 1);
                // AdmitSplice -> CreateJob(2) -> SubmitJob(2).
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord2.worker().dispatched[0].job_id, JobId::const_new::<2>());
                coord2
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<2>() });
                coord2.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: JobId::const_new::<2>(),
                    outcome: tag,
                    context_delta: vec!["b".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            });
            assert_eq!(recovered_done, Some(()));
        });
        assert_eq!(checked, Some(()));
    }

    struct FailingStore {
        fail_load: bool,
        fail_accept: bool,
        fail_reject: bool,
        snapshot_override: Option<EventLogSnapshot>,
        inner: InMemoryEventLogStore,
    }

    impl FailingStore {
        fn new(fail_load: bool, fail_accept: bool, fail_reject: bool) -> Self {
            Self {
                fail_load,
                fail_accept,
                fail_reject,
                snapshot_override: None,
                inner: InMemoryEventLogStore::new(),
            }
        }
    }

    impl EventLogStore for FailingStore {
        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            if self.fail_load {
                return Err(StoreError::Io {
                    op: crate::StoreIoOp::ReadFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
            }
            if let Some(snap) = &self.snapshot_override {
                return Ok(snap.clone());
            }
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
            if self.fail_accept {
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
            self.persist_rejected_with_cursor(id, reason, None)
        }

        fn persist_rejected_with_cursor(
            &mut self,
            id: EventId,
            reason: &str,
            cursor: Option<(JobId, crate::JobReportCursor)>,
        ) -> Result<(), StoreError> {
            if self.fail_reject {
                return Err(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::TimedOut,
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

    #[test]
    fn propagates_store_and_context_errors() {
        let load_err = Coordinator::recover(
            FailingStore::new(true, false, false),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(
            load_err.err(),
            Some(RuntimeError::Store(StoreError::Io {
                op: crate::StoreIoOp::ReadFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            }))
        );

        let max_ctx_id = symbiote_context::ContextId::const_new::<9_223_372_036_854_775_807>();
        let mut full_contexts = ContextStore::<String>::with_start_id(max_ctx_id);
        let _ = full_contexts.intern(Context::empty());
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked =
            wf.zip(Context::try_new(vec!["overflow".to_owned()]).ok()).map(|(wf, non_empty)| {
                let mut ctx_coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    full_contexts,
                );
                assert_eq!(
                    ctx_coord.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        non_empty,
                        GuardTag::const_new::<1>(),
                    ),
                    Err(RuntimeError::Context(ContextError::LimitExceeded))
                );

                let mut fail_acc = Coordinator::new(
                    FailingStore::new(false, true, false),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(
                    fail_acc.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    ),
                    Err(RuntimeError::Store(StoreError::Io {
                        op: crate::StoreIoOp::WriteFile,
                        kind: crate::StoreIoErrorKind::Interrupted,
                    }))
                );
                assert_eq!(fail_acc.view().session_id(), None);
                assert!(fail_acc.view().event_log().is_empty());
                assert_eq!(fail_acc.tick(), Ok(TickOutcome::Idle));
                assert_eq!(
                    fail_acc
                        .request_cancel(JobId::const_new::<99>())
                        .err()
                        .map(|e| { e.to_string().contains("refused by kernel") }),
                    Some(true)
                );
                assert_eq!(fail_acc.view().event_log().rejected().len(), 1);
                fail_acc.store_mut().fail_reject = true;
                assert_eq!(
                    fail_acc.request_cancel(JobId::const_new::<99>()),
                    Err(RuntimeError::Store(StoreError::Io {
                        op: crate::StoreIoOp::WriteFile,
                        kind: crate::StoreIoErrorKind::TimedOut,
                    }))
                );
                assert_eq!(fail_acc.view().event_log().rejected().len(), 1);
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn propagates_worker_report_store_errors() {
        let checked = sequence(vec![CapabilityId::const_new::<1>()]).ok().map(|wf| {
            let mut w_coord = Coordinator::new(
                FailingStore::new(false, false, false),
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert!(
                w_coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        Context::empty(),
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            assert!(w_coord.store().load_snapshot().is_ok());
            assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            w_coord.store_mut().fail_accept = true;
            w_coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            assert_eq!(
                w_coord.tick(),
                Err(RuntimeError::Store(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                }))
            );
            assert_eq!(
                w_coord.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
                Some(JobPhase::Submitted)
            );
            // Clearing the transient store fault replays the retained Started report.
            w_coord.store_mut().fail_accept = false;
            assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                w_coord.view().job(JobId::const_new::<1>()).map(JobRecord::phase),
                Some(JobPhase::Running)
            );

            w_coord.store_mut().fail_reject = true;
            w_coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
            assert_eq!(
                w_coord.tick(),
                Err(RuntimeError::Store(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::TimedOut,
                }))
            );
            assert!(w_coord.view().event_log().rejected().is_empty());
            // Clearing the transient store fault replays the retained refused report.
            w_coord.store_mut().fail_reject = false;
            assert_eq!(w_coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(w_coord.view().event_log().rejected().len(), 1);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn mid_session_persist_failures_leave_state_consistent_with_store() {
        let checked = sequence(vec![CapabilityId::const_new::<1>()]).ok().map(|wf| {
            let tag = GuardTag::const_new::<1>();
            let mut coord = Coordinator::new(
                FailingStore::new(false, false, false),
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );

            // Fail CreateJob persistence -> no job created, store replay matches live state.
            coord.store_mut().fail_accept = true;
            assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
            assert_eq!(coord.view().event_log().accepted().len(), 1);
            assert_eq!(coord.store().inner.accepted().len(), 1);

            // Recover CreateJob, then fail SubmitJob persistence -> no dispatch, phase stays Created.
            coord.store_mut().fail_accept = false;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let job = JobId::const_new::<2>();
            assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Created));

            coord.store_mut().fail_accept = true;
            assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
            assert_eq!(coord.view().job(job).map(JobRecord::phase), Some(JobPhase::Created));
            assert_eq!(coord.worker().dispatched.len(), 0);

            // Recover SubmitJob -> dispatches job; fail request_cancel -> no send_cancel.
            coord.store_mut().fail_accept = false;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.worker().dispatched.len(), 1);

            coord.store_mut().fail_accept = true;
            assert!(matches!(coord.request_cancel(job), Err(RuntimeError::Store(_))));
            assert_eq!(coord.worker().cancelled.len(), 0);
            assert_eq!(coord.view().job(job).map(JobRecord::is_cancel_requested), Some(false));

            // Move InDoubt + RetryEvidence, fail retry_job -> phase stays InDoubt.
            coord.store_mut().fail_accept = false;
            coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job });
            coord.worker_mut().reports.push_back(WorkerReport::RetryEvidence {
                job,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let retry_checked = coord
                .view()
                .event_log()
                .accepted()
                .last()
                .map(symbiote_event_log::Accepted::id)
                .map(|evidence_event| {
                    coord.store_mut().fail_accept = true;
                    assert!(matches!(
                        coord.retry_job(job, evidence_event),
                        Err(RuntimeError::Store(_))
                    ));
                    assert_eq!(
                        coord.view().job(job).map(JobRecord::phase),
                        Some(JobPhase::InDoubt)
                    );

                    coord.store_mut().fail_accept = false;
                    assert!(coord.retry_job(job, evidence_event).is_ok());
                });
            assert_eq!(retry_checked, Some(()));

            // Store history replays cleanly to exact live accepted count.
            let replayed = symbiote_kernel::ExecutionState::replay(coord.store().inner.accepted());
            assert_eq!(
                replayed.map(|st| st.view().event_log().accepted().len()),
                Ok(coord.view().event_log().accepted().len())
            );
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn propagates_env_and_replay_errors() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.map(|wf| {
            let mut max_env = DeterministicEnv::with_initial_ids(
                JobId::const_new::<9_223_372_036_854_775_807>(),
                ScopeInstanceId::const_new::<9_223_372_036_854_775_807>(),
                symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_807>(),
            );
            max_env.set_producer_next_seq(
                COORDINATOR_PRODUCER,
                symbiote_event_log::LocalSeq::const_new::<9_223_372_036_854_775_807>(),
            );
            max_env.set_producer_next_seq(
                WORKER_PRODUCER,
                symbiote_event_log::LocalSeq::const_new::<9_223_372_036_854_775_807>(),
            );
            let _ = crate::env::RuntimeEnv::next_event_id(&mut max_env, COORDINATOR_PRODUCER);
            let _ = crate::env::RuntimeEnv::next_event_id(&mut max_env, WORKER_PRODUCER);
            let _ = crate::env::RuntimeEnv::next_job_id(&mut max_env);

            let mut env_coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                max_env,
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert_eq!(
                env_coord.start_session(
                    SessionId::const_new::<1>(),
                    wf.clone(),
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                ),
                Err(RuntimeError::Env(EnvError::EventSeqExhausted(COORDINATOR_PRODUCER)))
            );
            let retry_err = EventId::try_new(2, 1)
                .ok()
                .map(|eid| env_coord.retry_job(JobId::const_new::<1>(), eid));
            assert_eq!(retry_err, Some(Err(RuntimeError::Env(EnvError::JobIdExhausted))));
            env_coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Started { job: JobId::const_new::<1>() });
            assert_eq!(
                env_coord.tick(),
                Err(RuntimeError::Env(EnvError::EventSeqExhausted(WORKER_PRODUCER)))
            );

            let mut replay_coord = make_coordinator(1);
            let start_acc = replay_coord.start_session(
                SessionId::const_new::<1>(),
                wf,
                Context::empty(),
                GuardTag::const_new::<1>(),
            );
            let checked_replay = start_acc.ok().map(|acc| {
                let mut bad_store = FailingStore::new(false, false, false);
                bad_store.snapshot_override = Some(EventLogSnapshot {
                    accepted: vec![acc.clone(), acc],
                    rejected: Vec::new(),
                });
                let rec_err = Coordinator::recover(
                    bad_store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(
                    rec_err.err(),
                    Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                );
            });
            assert_eq!(checked_replay, Some(()));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn colliding_runtime_env_skips_persist_rejected_on_repeat_event_ids() {
        struct CollidingEnv {
            inner: DeterministicEnv,
            scripted: VecDeque<EventId>,
        }

        impl crate::env::RuntimeEnv for CollidingEnv {
            fn next_event_id(
                &mut self,
                producer: symbiote_event_log::ProducerId,
            ) -> Result<EventId, EnvError> {
                if let Some(id) = self.scripted.pop_front() {
                    return Ok(id);
                }
                self.inner.next_event_id(producer)
            }

            fn next_job_id(&mut self) -> Result<JobId, EnvError> {
                self.inner.next_job_id()
            }

            fn next_scope_id(&mut self) -> Result<ScopeInstanceId, EnvError> {
                self.inner.next_scope_id()
            }

            fn next_revision_id(&mut self) -> Result<symbiote_kernel::RevisionId, EnvError> {
                self.inner.next_revision_id()
            }

            fn diagnostic_timestamp(&self) -> symbiote_event_log::DiagnosticTimestamp {
                self.inner.diagnostic_timestamp()
            }

            fn advance_past_state(&mut self, view: &symbiote_kernel::ExecutionView<'_>) {
                self.inner.advance_past_state(view);
            }
        }

        let checked = sequence(vec![CapabilityId::const_new::<1>()])
            .ok()
            .zip(EventId::try_new(1, 1).ok().zip(EventId::try_new(2, 1).ok()))
            .map(|(wf, (e_acc, e_rej))| {
                let mut inner = DeterministicEnv::new();
                inner.set_producer_next_seq(
                    COORDINATOR_PRODUCER,
                    symbiote_event_log::LocalSeq::const_new::<2>(),
                );
                let mut env = CollidingEnv {
                    inner,
                    // 1:1 accepted by start_session, then reused for coordinator command,
                    // then 2:1 rejected once, then 2:1 reused and 1:1 reused for worker reports.
                    scripted: VecDeque::from([e_acc, e_acc, e_rej, e_rej, e_acc]),
                };
                // Exercise forwarding methods on the test wrapper for full coverage.
                assert!(crate::env::RuntimeEnv::next_job_id(&mut env).is_ok());
                assert!(crate::env::RuntimeEnv::next_scope_id(&mut env).is_ok());
                assert!(crate::env::RuntimeEnv::next_revision_id(&mut env).is_ok());
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    env,
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                let tag = GuardTag::const_new::<1>();
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );

                // Reusing accepted EventId 1:1 returns RuntimeError::Refused (not StoreError::DuplicateEvent).
                assert_eq!(
                    coord.request_cancel(JobId::const_new::<99>()),
                    Err(RuntimeError::Refused {
                        id: e_acc,
                        refusal: Refusal::RepeatedAcceptedId(e_acc),
                    })
                );
                assert_eq!(coord.store().rejected_reasons().len(), 0);

                // Fresh worker refusal persists 2:1 once; repeating 2:1 and 1:1 returns ReportRefused without persisting.
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.store().rejected_reasons().len(), 1);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.store().rejected_reasons().len(), 1);
                assert!(coord.view().event_log().contains_accepted(e_acc));
                assert!(!coord.view().event_log().contains_rejected(e_acc));
                assert!(coord.view().event_log().contains_rejected(e_rej));

                // Next tick falls through to DeterministicEnv once scripted IDs drain.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Exercise CollidingEnv::advance_past_state via Coordinator::recover.
                let recovered = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    CollidingEnv { inner: DeterministicEnv::new(), scripted: VecDeque::new() },
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                );
                assert!(recovered.is_ok());
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn retires_created_job_on_join_context_overflow() {
        let join_wf = symbiote_atlas::fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok();
        let checked_overflow = join_wf.map(|wf| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );

            // Fork job 1 completes.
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

            // Create and submit branch jobs 2 and 3.
            for _ in 0..4 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let left_items: Vec<String> = (0..180).map(|i| format!("l-{i}")).collect();
            let right_items: Vec<String> = (0..120).map(|i| format!("r-{i}")).collect();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: left_items,
                expansion: None,
            });
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j3,
                outcome: tag,
                context_delta: right_items,
                expansion: None,
            });
            for _ in 0..4 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }

            // Create join job 4 (Created), then tick retires it as Failed(ValidationRejected)
            // without submitting, dispatching, leaking capacity, or looping.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j4 = JobId::const_new::<4>();
            assert_eq!(coord.view().job(j4).map(JobRecord::phase), Some(JobPhase::Created));
            let dispatched_before = coord.worker().dispatched.len();

            let fail_tick = coord.tick();
            assert!(matches!(
                fail_tick,
                Ok(TickOutcome::Progressed(ref accepted))
                    if matches!(
                        accepted.payload(),
                        Fact::JobFailed {
                            job,
                            reason: FailureKind::ValidationRejected,
                            ..
                        } if *job == j4
                    )
            ));
            assert_eq!(coord.view().job(j4).map(JobRecord::phase), Some(JobPhase::Failed));
            assert_eq!(coord.view().admission_count(), 0);
            assert_eq!(coord.worker().dispatched.len(), dispatched_before);
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
        });
        assert_eq!(checked_overflow, Some(()));
    }

    #[test]
    fn keeps_created_job_on_missing_context_during_submit() {
        let linear_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked_missing = linear_wf.map(|wf| {
            let mut orig = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            assert!(
                orig.start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag).is_ok()
            );
            // CreateJob(1) only.
            assert_eq!(orig.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // Recovery with an empty ContextStore fails closed immediately.
            let recovered = Coordinator::recover(
                orig.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert_eq!(
                recovered.err(),
                Some(RuntimeError::IncompleteContextRecovery(
                    symbiote_context::ContextId::const_new::<1>()
                ))
            );

            // Defense-in-depth: even if ContextStore loses a key on a live Coordinator,
            // submit_and_dispatch returns MissingContext and preserves Created.
            orig.contexts = ContextStore::new();
            let j1 = JobId::const_new::<1>();
            assert_eq!(
                orig.tick(),
                Err(RuntimeError::Kernel(KernelError::MissingContext(
                    symbiote_context::ContextId::const_new::<1>()
                )))
            );
            assert_eq!(orig.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
            assert_eq!(orig.view().admission_count(), 0);
            assert_eq!(orig.worker().dispatched.len(), 0);
        });
        assert_eq!(checked_missing, Some(()));
    }

    #[test]
    fn refuses_premature_succeeded_without_killing_non_running_job() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let missing_id = PatternId::try_new("core/absent".to_owned()).ok();
        let checked = wf.zip(missing_id).map(|(wf, missing_id)| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );

            // Phase Created: premature Succeeded with invalid expansion, overflowing delta,
            // or valid delta must be refused without failing the job or interning context.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
            let ctx_count = coord.contexts().len();
            for report in [
                WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: missing_id.clone(),
                        version: None,
                    }),
                },
                WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                    expansion: None,
                },
                WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["premature".to_owned()],
                    expansion: None,
                },
            ] {
                coord.worker_mut().reports.push_back(report);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
                assert_eq!(coord.contexts().len(), ctx_count);
            }

            // Phase Submitted: premature Succeeded with invalid payload stays Submitted.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: Some(ExpansionProposal::PatternRef {
                    id: missing_id.clone(),
                    version: None,
                }),
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

            // Phase InDoubt: premature Succeeded with overflowing delta stays InDoubt.
            coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

            // Job can still reconcile to Running and complete the Session cleanly.
            coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["ok".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        });
        assert_eq!(checked, Some(()));
    }

    fn overflowing_composite_join_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let child_wf = sequence(vec![CapabilityId::const_new::<50>()]).ok();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3],
            CapabilityId::const_new::<1>(),
        )
        .ok();
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok();
        let t3 = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p5],
            CapabilityId::const_new::<3>(),
        )
        .ok();
        let t4 = child_wf.and_then(|c| {
            Transition::try_composite(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                vec![p6],
                c,
            )
            .ok()
        });
        t1.zip(t2)
            .zip(t3)
            .zip(t4)
            .and_then(|(((t1, t2), t3), t4)| {
                PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4]).ok()
            })
            .and_then(|net| WorkflowNet::try_new(net, p1, p6, Vec::new()).ok())
    }

    #[test]
    fn rejects_overflowing_composite_entry_and_preserves_missing_context() {
        let checked = overflowing_composite_join_workflow().map(|wf| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );

            // Run t1 -> emits onto p2 and p3; run t2 (+130) and t3 (+130).
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j1 = JobId::const_new::<1>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["seed".to_owned()],
                expansion: None,
            });
            for _ in 0..6 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: (0..130).map(|i| format!("a-{i}")).collect(),
                expansion: None,
            });
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j3,
                outcome: tag,
                context_delta: (0..130).map(|i| format!("b-{i}")).collect(),
                expansion: None,
            });
            for _ in 0..4 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }

            // Recovering with an empty ContextStore fails closed immediately.
            let recovered = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert_eq!(
                recovered.err(),
                Some(RuntimeError::IncompleteContextRecovery(
                    symbiote_context::ContextId::const_new::<1>()
                ))
            );

            // Defense-in-depth: missing context during composite entry preserves ready tokens.
            let saved_contexts = coord.contexts().clone();
            coord.contexts = ContextStore::new();
            assert!(matches!(
                coord.tick(),
                Err(RuntimeError::Kernel(KernelError::MissingContext(_)))
            ));
            assert_eq!(coord.view().ready_composite_entries().len(), 1);
            coord.contexts = saved_contexts;

            // Live coordinator rejects overflowing composite entry once without creating child scope.
            let outcome = coord.tick();
            assert!(matches!(
                outcome,
                Ok(TickOutcome::Progressed(ref accepted))
                    if matches!(
                        accepted.payload(),
                        Fact::CompositeEntryRejected {
                            parent_scope,
                            transition,
                            reason: CompositeEntryRejectionReason::ContextLimitExceeded,
                            ..
                        } if *parent_scope == ROOT_SCOPE_ID
                            && *transition == TransitionId::const_new::<4>()
                    )
            ));
            assert_eq!(coord.view().ready_composite_entries(), Vec::new());
            assert_eq!(coord.view().scope_rollup().len(), 1);
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));

            // Recovery after CompositeEntryRejected validates all consumed token contexts.
            let recovered_after_reject = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
            );
            assert!(recovered_after_reject.is_ok());
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn recover_rejects_stale_context_store_before_reallocating_context_id() {
        let wf = symbiote_atlas::fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok();
        let init = Context::try_new(vec!["goal".to_owned()]).ok();
        let checked = wf.zip(init).map(|(wf, init_ctx)| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            assert!(coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok());

            // Fork job 1 completes with empty delta so both branches share ContextId(1).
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

            // Create and submit branch jobs 2 (left) and 3 (right).
            for _ in 0..4 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }

            // Take an earlier ContextStore snapshot containing only ContextId(1).
            let stale_contexts = coord.contexts().clone();
            assert_eq!(stale_contexts.len(), 1);

            // Persist left job 2 success under ContextId(2).
            let j2 = JobId::const_new::<2>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: vec!["left-result".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // Recovering with stale_contexts lacking ContextId(2) must fail closed
            // instead of allowing right success to re-allocate ContextId(2).
            let stale_rec = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                stale_contexts,
            );
            assert_eq!(
                stale_rec.err(),
                Some(RuntimeError::IncompleteContextRecovery(
                    symbiote_context::ContextId::const_new::<2>()
                ))
            );

            // Recovering with the full ContextStore preserves left-result and joins both branches.
            let full_rec = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
            );
            let completed = full_rec.ok().map(|mut rec| {
                let j3 = JobId::const_new::<3>();
                rec.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                rec.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j3,
                    outcome: tag,
                    context_delta: vec!["right-result".to_owned()],
                    expansion: None,
                });
                // Started(j3), Succeeded(j3), CreateJob(j4), SubmitJob(j4).
                for _ in 0..4 {
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                assert_eq!(
                    rec.worker().dispatched[0].input.context().items(),
                    &["goal".to_owned(), "left-result".to_owned(), "right-result".to_owned()]
                );
            });
            assert_eq!(completed, Some(()));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn recover_validates_composite_entered_and_exited_contexts() {
        let comp_wf = sequence(vec![CapabilityId::const_new::<1>()])
            .ok()
            .and_then(|child| composite_step(child).ok());
        let checked_comp = comp_wf.map(|wf| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<9>(), wf, Context::empty(), tag).is_ok()
            );
            // EnterComposite -> CreateJob(1) -> SubmitJob(1).
            for _ in 0..3 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            let j1 = JobId::const_new::<1>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["child-done".to_owned()],
                expansion: None,
            });
            // Started -> Succeeded -> ExitComposite.
            for _ in 0..3 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            let recovered = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
            );
            assert_eq!(
                recovered.ok().map(|mut c| c.tick().map(|o| o.kind())),
                Some(Ok(TickKind::Completed))
            );
        });
        assert_eq!(checked_comp, Some(()));
    }

    #[test]
    fn preserves_running_job_and_pending_report_on_missing_context_or_store_exhaustion() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let init = Context::try_new(vec!["goal".to_owned()]).ok();
        let checked = wf.zip(init).map(|(wf, init_ctx)| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx, tag).is_ok()
            );
            // CreateJob(1), SubmitJob(1), Started(1) -> Running.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

            // MissingContext during Succeeded must fail closed without killing Running job
            // and retain pending_report until context is restored.
            let saved_contexts = coord.contexts().clone();
            coord.contexts = ContextStore::new();
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["done".to_owned()],
                expansion: None,
            });
            assert_eq!(
                coord.tick(),
                Err(RuntimeError::Kernel(KernelError::MissingContext(
                    symbiote_context::ContextId::const_new::<1>()
                )))
            );
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
            assert!(coord.pending_reports.front().is_some());

            // Restoring ContextStore replays the retained Succeeded report to completion.
            coord.contexts = saved_contexts;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));

            // ContextStore ID exhaustion during Succeeded also propagates RuntimeError::Context
            // and retains pending_report without turning success into ValidationRejected.
            let max_ctx_id = symbiote_context::ContextId::const_new::<9_223_372_036_854_775_807>();
            let mut exhausted = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::with_start_id(max_ctx_id),
            );
            assert!(
                exhausted
                    .start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                    .is_ok()
            );
            assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            exhausted.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(exhausted.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            exhausted.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["needs-new-id".to_owned()],
                expansion: None,
            });
            assert_eq!(exhausted.tick(), Err(RuntimeError::Context(ContextError::LimitExceeded)));
            assert_eq!(exhausted.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
            assert!(exhausted.pending_reports.front().is_some());
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn dispatch_rejection_releases_capacity_so_queued_sibling_runs() {
        let wf = symbiote_atlas::fan_out_join(
            CapabilityId::const_new::<1>(),
            vec![CapabilityId::const_new::<2>(), CapabilityId::const_new::<3>()],
            CapabilityId::const_new::<4>(),
        )
        .ok();
        let checked = wf.map(|wf| {
            let mut coord = make_coordinator(1);
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );

            // Fork job 1 completes and queues two branch jobs (2 and 3) at capacity 1.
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
            // Started(j1), Succeeded(j1), CreateJob(j2), CreateJob(j3).
            for _ in 0..4 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }

            // First queued branch job 2 hits DispatchRejected: emits only JobSubmitted on this tick.
            let accepted_before = coord.view().event_log().len();
            coord.worker_mut().reject_dispatch = Some("offline".to_owned());
            assert_eq!(
                coord.tick(),
                Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
            );
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            assert_eq!(coord.view().event_log().len(), accepted_before + 1);
            assert_eq!(coord.pending_dispatch_failure, Some(j2));
            assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Submitted));

            // Next tick flushes JobFailed(CapabilityError) and releases admission capacity.
            let flush = coord.tick();
            assert!(matches!(
                flush,
                Ok(TickOutcome::Progressed(ref accepted))
                    if matches!(
                        accepted.payload(),
                        Fact::JobFailed {
                            job,
                            reason: FailureKind::CapabilityError,
                            ..
                        } if *job == j2
                    )
            ));
            assert_eq!(coord.pending_dispatch_failure, None);
            assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Failed));
            assert_eq!(coord.view().admission_count(), 0);

            // Clearing reject_dispatch allows queued sibling job 3 to submit and complete.
            coord.worker_mut().reject_dispatch = None;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Submitted));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j3,
                outcome: tag,
                context_delta: vec!["sibling-ok".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j3).map(JobRecord::phase), Some(JobPhase::Succeeded));
        });
        assert_eq!(checked, Some(()));
    }

    struct CountdownFailStore {
        inner: InMemoryEventLogStore,
        fail_on_accept: usize,
    }

    impl EventLogStore for CountdownFailStore {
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
            if self.fail_on_accept > 0 {
                self.fail_on_accept -= 1;
                if self.fail_on_accept == 0 {
                    return Err(StoreError::Io {
                        op: crate::StoreIoOp::WriteFile,
                        kind: crate::StoreIoErrorKind::Interrupted,
                    });
                }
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

        fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
            self.inner.job_report_cursors()
        }
    }

    #[test]
    fn dispatch_rejection_retains_pending_failure_across_transient_store_error() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.map(|wf| {
            // 1=StartSession, 2=CreateJob, 3=SubmitJob, 4=ReportFailure(FAIL once).
            let mut coord = Coordinator::new(
                CountdownFailStore { inner: InMemoryEventLogStore::new(), fail_on_accept: 4 },
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker { reject_dispatch: Some("offline".to_owned()), ..MockWorker::default() },
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            let tag = GuardTag::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );
            assert!(coord.store().load_snapshot().is_ok());
            if let Ok(eid) = EventId::try_new(9, 1) {
                assert_eq!(coord.store_mut().persist_rejected(eid, "noop"), Ok(()));
            }
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                coord.tick(),
                Err(RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned())))
            );
            let j1 = JobId::const_new::<1>();
            assert_eq!(coord.pending_dispatch_failure, Some(j1));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

            // Next tick tries to flush ReportFailure and hits transient store error #4.
            assert_eq!(
                coord.tick(),
                Err(RuntimeError::Store(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                }))
            );
            assert_eq!(coord.pending_dispatch_failure, Some(j1));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

            // Subsequent tick flushes pending_dispatch_failure and releases admission capacity.
            let flush = coord.tick();
            assert!(matches!(
                flush,
                Ok(TickOutcome::Progressed(ref accepted))
                    if matches!(
                        accepted.payload(),
                        Fact::JobFailed {
                            job,
                            reason: FailureKind::CapabilityError,
                            ..
                        } if *job == j1
                    )
            ));
            assert_eq!(coord.pending_dispatch_failure, None);
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));
            assert_eq!(coord.view().admission_count(), 0);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn mark_in_doubt_recovers_orphaned_submitted_job_after_crash_and_refuses_created_job() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let mut before = make_coordinator(1);
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            before.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;

            // Created job refuses mark_in_doubt.
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert!(matches!(before.mark_in_doubt(j1), Err(RuntimeError::Refused { .. })));

            // SubmitJob commits, dispatch rejects, then process crashes before next tick.
            before.worker_mut().reject_dispatch = Some("offline".to_owned());
            let expected_err =
                RuntimeError::Worker(WorkerError::DispatchRejected("offline".to_owned()));
            assert_eq!(before.tick(), Err(expected_err));
            assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));

            let mut recovered = Coordinator::recover(
                before.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                before.contexts().clone(),
            )
            .ok()?;

            // Recovered coordinator marks unowned Submitted job InDoubt, retries, and completes.
            let marked = recovered.mark_in_doubt(j1).ok()?;
            assert!(matches!(marked.payload(), Fact::JobInDoubt { job, .. } if *job == j1));
            assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

            let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<9>());
            recovered
                .worker_mut()
                .reports
                .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
            let evidence_id = match recovered.tick().ok()? {
                TickOutcome::Progressed(acc) => acc.id(),
                _ => return None,
            };
            assert!(recovered.retry_job(j1, evidence_id).is_ok());

            let j2 = JobId::const_new::<2>();
            assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            recovered.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
            recovered.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: vec!["recovered".to_owned()],
                expansion: None,
            });
            assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn refuses_premature_worker_failed_on_created_job() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.map(|wf| {
            let mut coord = make_coordinator(2);
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );

            // CreateJob(1) only; job 1 has never been submitted or dispatched to a worker.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));

            for reason in [FailureKind::CapabilityError, FailureKind::Cancelled] {
                coord.worker_mut().reports.push_back(WorkerReport::Failed { job: j1, reason });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Created));
            }

            // Undispatched job can still submit, execute, and complete cleanly.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["ok".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn capacity_exceeded_surfaces_terminal_error_and_retains_pending_report() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let checked = wf.map(|wf| {
            // Capacity of 4 accepted events: StartSession, CreateJob, SubmitJob, MarkRunning.
            let mut coord = Coordinator {
                persisted: super::super::PersistedState::with_max_events(
                    InMemoryEventLogStore::new(),
                    symbiote_event_log::EventCapacity::const_new::<4>(),
                ),
                catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                worker: MockWorker::default(),
                env: DeterministicEnv::new(),
                policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                contexts: ContextStore::<String>::new(),
                context_sink: super::super::NoopContextSink,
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
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.view().event_log().len(), 4);
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

            // Event #5 hits EventLog capacity before allocating EventId or persisting a rejection:
            // must surface EventLogCapacityExceeded and retain pending_report cleanly.
            let contexts_before = coord.contexts().len();
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["done".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
            assert!(coord.pending_reports.front().is_some());
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
            assert_eq!(coord.store().rejected_reasons(), []);
            assert!(coord.view().event_log().rejected().is_empty());
            assert_eq!(coord.contexts().len(), contexts_before);

            // Subsequent ticks and direct coordinator commands fail closed without burning EventIds.
            assert_eq!(coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
            assert_eq!(coord.request_cancel(j1), Err(RuntimeError::EventLogCapacityExceeded));
            assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::EventLogCapacityExceeded));
            assert_eq!(
                coord.record_retry_evidence(
                    j1,
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                ),
                Err(RuntimeError::EventLogCapacityExceeded)
            );
            if let Ok(eid) = EventId::try_new(1, 1) {
                assert_eq!(coord.retry_job(j1, eid), Err(RuntimeError::EventLogCapacityExceeded));
            }
            assert!(coord.pending_reports.front().is_some());
            assert_eq!(coord.store().rejected_reasons(), []);
            assert!(coord.view().event_log().rejected().is_empty());
            assert_eq!(coord.contexts().len(), contexts_before);
        });
        assert_eq!(checked, Some(()));
    }

    #[derive(Debug)]
    struct SharedOrderStore {
        inner: InMemoryEventLogStore,
        events: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl EventLogStore for SharedOrderStore {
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
            let label = match event.payload() {
                Fact::SessionStarted { initial_context_id, .. } => {
                    format!("fact:start:{initial_context_id}")
                }
                Fact::JobSucceeded { output_context_id, .. } => {
                    format!("fact:succ:{output_context_id}")
                }
                _ => "fact:other".to_owned(),
            };
            self.events.borrow_mut().push(label);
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
        fn job_report_cursors(&self) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
            self.inner.job_report_cursors()
        }
    }

    #[derive(Debug)]
    struct RecordingContextSink {
        events: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
        fail_next: bool,
        persisted: Vec<(symbiote_context::ContextId, Context<String>)>,
    }

    impl super::super::ContextStoreSink<String> for RecordingContextSink {
        fn persist_context(
            &mut self,
            id: symbiote_context::ContextId,
            context: &Context<String>,
        ) -> Result<(), StoreError> {
            if self.fail_next {
                self.fail_next = false;
                return Err(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::StorageFull,
                });
            }
            self.events.borrow_mut().push(format!("ctx:{id}"));
            self.persisted.push((id, context.clone()));
            Ok(())
        }
    }

    #[test]
    fn context_sink_persists_before_referencing_fact_and_rolls_back_on_error() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let checked = (|| -> Option<()> {
            let order = Rc::new(RefCell::new(Vec::new()));
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;

            let mut coord = Coordinator::with_context_sink(
                SharedOrderStore { inner: InMemoryEventLogStore::new(), events: Rc::clone(&order) },
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
                RecordingContextSink {
                    events: Rc::clone(&order),
                    fail_next: true,
                    persisted: Vec::new(),
                },
            );

            // Failing context sink aborts start_session before mutating contexts or event log.
            assert_eq!(
                coord
                    .start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx.clone(), tag,),
                Err(RuntimeError::Store(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::StorageFull,
                }))
            );
            assert!(coord.contexts().is_empty());
            assert!(coord.view().event_log().is_empty());

            // Retrying succeeds and persists ctx:1 strictly before fact:start:1.
            assert!(coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok());
            assert_eq!(coord.context_sink().persisted.len(), 1);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j1 = JobId::const_new::<1>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["done".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.context_sink.fail_next = true;
            assert_eq!(
                coord.tick(),
                Err(RuntimeError::Store(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::StorageFull,
                }))
            );
            assert!(coord.pending_reports.front().is_some());
            assert_eq!(coord.contexts().len(), 1);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            let recorded = order.borrow().clone();
            let ctx1 = recorded.iter().position(|s| s == "ctx:1")?;
            let start1 = recorded.iter().position(|s| s == "fact:start:1")?;
            let ctx2 = recorded.iter().position(|s| s == "ctx:2")?;
            let succ2 = recorded.iter().position(|s| s == "fact:succ:2")?;
            assert!(ctx1 < start1);
            assert!(ctx2 < succ2);

            // Recover with an explicit context sink works cleanly.
            let recovered = Coordinator::recover_with_context_sink(
                coord.store().inner.clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
                RecordingContextSink {
                    events: Rc::clone(&order),
                    fail_next: false,
                    persisted: Vec::new(),
                },
            )
            .ok()?;
            assert_eq!(recovered.context_sink().persisted.len(), 0);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn truncates_oversized_late_notification_detail_on_utf8_boundary_without_wedging() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // 5 MiB multi-byte UTF-8 detail (exceeding MAX_EVENT_LOG_LINE_BYTES) is truncated
            // cleanly on a UTF-8 char boundary and persists without wedging pending_report.
            let mut huge_detail = "a".repeat(super::super::MAX_LATE_NOTIFICATION_DETAIL_BYTES - 1);
            huge_detail.push('\u{1F680}');
            huge_detail.push_str(&"b".repeat(5 * 1024 * 1024));
            coord
                .worker_mut()
                .reports
                .push_back(WorkerReport::LateNotification { job: j1, detail: huge_detail });
            let outcome = coord.tick().ok()?;
            assert!(coord.pending_reports.is_empty());
            match outcome {
                TickOutcome::Progressed(accepted) => match accepted.payload() {
                    Fact::LateNotificationRecorded { detail, .. } => {
                        assert_eq!(
                            detail.len(),
                            super::super::MAX_LATE_NOTIFICATION_DETAIL_BYTES - 1
                        );
                    }
                    _ => return None,
                },
                _ => return None,
            }
            // Next tick proceeds cleanly instead of wedging.
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn make_capped_mock_coordinator(
        max_events: symbiote_event_log::EventCapacity,
    ) -> Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        MockWorker,
        DeterministicEnv,
    > {
        Coordinator {
            persisted: super::super::PersistedState::with_max_events(
                InMemoryEventLogStore::new(),
                max_events,
            ),
            catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            worker: MockWorker::default(),
            env: DeterministicEnv::new(),
            policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            contexts: ContextStore::<String>::new(),
            context_sink: super::super::NoopContextSink,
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
        }
    }

    #[test]
    fn capacity_prechecks_prevent_context_and_id_mutations_across_entry_points() {
        use crate::env::RuntimeEnv as _;

        let checked = (|| -> Option<()> {
            let tag = GuardTag::const_new::<1>();
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let init_ctx = Context::try_new(vec!["goal".to_owned()]).ok()?;
            let cap1 = symbiote_event_log::EventCapacity::const_new::<1>();

            // 1. start_session on an already-full capacity-1 coordinator leaves contexts untouched.
            let mut full_coord = make_capped_mock_coordinator(cap1);
            full_coord
                .start_session(SessionId::const_new::<1>(), wf.clone(), init_ctx.clone(), tag)
                .ok()?;
            assert_eq!(
                full_coord.start_session(
                    SessionId::const_new::<1>(),
                    wf.clone(),
                    init_ctx.clone(),
                    tag,
                ),
                Err(RuntimeError::EventLogCapacityExceeded)
            );
            assert_eq!(full_coord.contexts().len(), 1);

            // 2. CreateJob and retry_job at capacity 1 do not advance env.next_job_id().
            let mut atomic_coord = make_capped_mock_coordinator(cap1);
            atomic_coord
                .start_session(SessionId::const_new::<2>(), wf.clone(), init_ctx.clone(), tag)
                .ok()?;
            assert_eq!(atomic_coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
            assert_eq!(
                atomic_coord.retry_job(JobId::const_new::<1>(), EventId::try_new(1, 1).ok()?),
                Err(RuntimeError::EventLogCapacityExceeded)
            );
            assert_eq!(atomic_coord.env.next_job_id(), Ok(JobId::const_new::<1>()));

            // 3. EnterComposite at capacity 1 does not intern contexts or advance next_scope_id().
            let comp_wf = composite_step(wf).ok()?;
            let mut comp_coord = make_capped_mock_coordinator(cap1);
            comp_coord.start_session(SessionId::const_new::<3>(), comp_wf, init_ctx, tag).ok()?;
            assert_eq!(comp_coord.tick(), Err(RuntimeError::EventLogCapacityExceeded));
            assert_eq!(comp_coord.contexts().len(), 1);
            assert_eq!(comp_coord.env.next_scope_id(), Ok(ScopeInstanceId::const_new::<2>()));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn direct_commands_reject_ahead_of_unflushed_pending_dispatch_failure() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            // Capacity 4: StartSession (1), CreateJob (2), SubmitJob (3), plus 1 final slot
            // reserved for flushing JobFailed(CapabilityError) on the next tick.
            let mut coord = Coordinator {
                persisted: super::super::PersistedState::with_max_events(
                    InMemoryEventLogStore::new(),
                    symbiote_event_log::EventCapacity::const_new::<4>(),
                ),
                catalog: InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                worker: MockWorker {
                    reject_dispatch: Some("worker offline".to_owned()),
                    ..MockWorker::default()
                },
                env: DeterministicEnv::new(),
                policy: SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                contexts: ContextStore::<String>::new(),
                context_sink: super::super::NoopContextSink,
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
            coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(
                coord.tick(),
                Err(RuntimeError::Worker(WorkerError::DispatchRejected(
                    "worker offline".to_owned()
                )))
            );
            assert_eq!(coord.pending_dispatch_failure, Some(j1));
            assert_eq!(coord.view().event_log().len(), 3);

            // Direct commands fail closed without consuming the last slot or sending cancel.
            let wf_again = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            assert_eq!(
                coord.start_session(
                    SessionId::const_new::<2>(),
                    wf_again,
                    Context::try_new(vec!["blocked".to_owned()]).ok()?,
                    tag,
                ),
                Err(RuntimeError::PendingDispatchFailure(j1))
            );
            assert_eq!(coord.contexts().len(), 1);
            assert_eq!(coord.request_cancel(j1), Err(RuntimeError::PendingDispatchFailure(j1)));
            assert_eq!(coord.worker().cancelled.len(), 0);
            assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::PendingDispatchFailure(j1)));
            assert_eq!(
                coord.retry_job(j1, EventId::try_new(1, 1).ok()?),
                Err(RuntimeError::PendingDispatchFailure(j1))
            );
            assert_eq!(coord.view().event_log().len(), 3);

            // Next tick cleanly flushes CapabilityError into the final event slot.
            let flushed = coord.tick().ok()?;
            assert_eq!(flushed.kind(), TickKind::Progressed);
            assert_eq!(coord.pending_dispatch_failure, None);
            assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn schedule_or_diagnose_requires_all_scopes_drained_before_completed() {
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
        .ok();
        let t2 = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4],
            CapabilityId::const_new::<2>(),
        )
        .ok();
        let wf = t1
            .zip(t2)
            .and_then(|(a, b)| PetriNet::try_new(vec![p1, p2, p3, p4], vec![a, b]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, vec![p4]).ok());
        let checked = wf.map(|wf| {
            let tag = GuardTag::const_new::<1>();
            let mut coord = make_coordinator(2);
            assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).is_ok()
            );
            // Run T1 so root exit (p2) has a token while Terminal side-branch T2 (p3 -> p4) is still ready.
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

            assert!(coord.view().is_root_exited());
            assert!(!coord.view().is_all_scopes_drained());
            // Explicit drain gate must return Idle rather than premature Completed.
            assert_eq!(coord.schedule_or_diagnose(), Ok(TickOutcome::Idle));

            // Drain side-branch T2; now schedule_or_diagnose returns Completed.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j2 = JobId::const_new::<2>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert!(coord.view().is_all_scopes_drained());
            assert!(matches!(coord.schedule_or_diagnose(), Ok(TickOutcome::Completed(_))));
        });
        assert_eq!(checked, Some(()));
    }

    fn seed_state_before_max_revision(
        wf: WorkflowNet<CapabilityId, GuardTag>,
        exp: &WorkflowNet<CapabilityId, GuardTag>,
        ctx_id: symbiote_context::ContextId,
        tag: GuardTag,
    ) -> Option<symbiote_kernel::ExecutionState> {
        let mut state = symbiote_kernel::ExecutionState::new();
        let mut seq = 0u64;
        let mut step = |st: &mut symbiote_kernel::ExecutionState, cmd: symbiote_kernel::Command| {
            seq += 1;
            let eid = EventId::try_new(1, seq).ok()?;
            st.apply(symbiote_event_log::Proposal::new(eid, cmd)).ok()
        };
        let j1 = JobId::const_new::<1>();
        let rev_before_max = symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_806>();
        drop(step(
            &mut state,
            symbiote_kernel::Command::StartSession {
                session: SessionId::const_new::<1>(),
                workflow: wf,
                initial_context_id: ctx_id,
                entry_outcome: tag,
                run_salt: None,
            },
        )?);
        drop(step(
            &mut state,
            symbiote_kernel::Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: j1,
                transition: TransitionId::const_new::<1>(),
                selected_indices: vec![0],
            },
        )?);
        drop(step(
            &mut state,
            symbiote_kernel::Command::SubmitJob {
                job: j1,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            },
        )?);
        drop(step(&mut state, symbiote_kernel::Command::MarkRunning { job: j1 })?);
        let succ1 = step(
            &mut state,
            symbiote_kernel::Command::ReportSuccess {
                job: j1,
                outcome: tag,
                output_context_id: ctx_id,
                proposed_expansion: Some(exp.clone()),
            },
        )?
        .id();
        drop(step(
            &mut state,
            symbiote_kernel::Command::AdmitSplice {
                scope: ROOT_SCOPE_ID,
                source_result_event: succ1,
                new_revision: rev_before_max,
            },
        )?);
        let next_tid = state.view().ready_atomic_transitions()[0].transition;
        let j2 = JobId::const_new::<2>();
        drop(step(
            &mut state,
            symbiote_kernel::Command::CreateJob {
                scope: ROOT_SCOPE_ID,
                job: j2,
                transition: next_tid,
                selected_indices: vec![0],
            },
        )?);
        drop(step(
            &mut state,
            symbiote_kernel::Command::SubmitJob {
                job: j2,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
            },
        )?);
        drop(step(&mut state, symbiote_kernel::Command::MarkRunning { job: j2 })?);
        drop(step(
            &mut state,
            symbiote_kernel::Command::ReportSuccess {
                job: j2,
                outcome: tag,
                output_context_id: ctx_id,
                proposed_expansion: Some(exp.clone()),
            },
        )?);
        Some(state)
    }

    #[test]
    fn admit_splice_at_revision_max_retries_after_transient_store_error() {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
        let exp = sequence(vec![CapabilityId::const_new::<2>()]).ok();
        let checked = wf.zip(exp).and_then(|(wf, exp)| {
            let tag = GuardTag::const_new::<1>();
            let rev_before_max =
                symbiote_kernel::RevisionId::const_new::<9_223_372_036_854_775_806>();
            let mut contexts = ContextStore::<String>::new();
            let ctx_id = contexts.intern(Context::empty()).ok()?;
            let seed_state = seed_state_before_max_revision(wf, &exp, ctx_id, tag)?;

            let mut store = FailingStore::new(false, false, false);
            for acc in seed_state.event_log().accepted() {
                store.persist_accepted(acc).ok()?;
            }
            store.fail_accept = true;
            let mut coord = Coordinator::recover(
                store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                contexts,
            )
            .ok()?;

            // Transient store failure during AdmitSplice at RevisionId::MAX must not burn RevisionId::MAX.
            assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
            assert_eq!(coord.view().highest_revision(), rev_before_max);
            assert_eq!(coord.view().pending_expansions().len(), 1);

            // Clearing store failure lets retry admit RevisionId::MAX cleanly.
            coord.store_mut().fail_accept = false;
            let admitted = coord.tick();
            assert!(matches!(
                admitted,
                Ok(TickOutcome::Progressed(ref acc))
                    if matches!(
                        acc.payload(),
                        Fact::SpliceAdmitted {
                            new_revision,
                            ..
                        } if *new_revision == symbiote_kernel::RevisionId::MAX
                    )
            ));
            assert_eq!(coord.view().highest_revision(), symbiote_kernel::RevisionId::MAX);

            // Next expansion at RevisionId::MAX cleanly emits RevisionSpaceExhausted.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j3 = JobId::const_new::<3>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j3,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: Some(ExpansionProposal::Inline(exp)),
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let rejected = coord.tick();
            assert!(matches!(
                rejected,
                Ok(TickOutcome::Progressed(ref acc))
                    if matches!(
                        acc.payload(),
                        Fact::SpliceRejected {
                            reason: symbiote_kernel::SpliceRejectionReason::RevisionSpaceExhausted,
                            ..
                        }
                    )
            ));
            Some(())
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn recover_rejects_forged_zero_port_composite_entry_context() {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let child = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            CapabilityId::const_new::<10>(),
        )
        .ok()
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok());
        let wf = child.and_then(|child_wf| {
            Transition::try_composite(
                TransitionId::const_new::<1>(),
                vec![InputPort::control(p1, None)],
                vec![p2],
                child_wf,
            )
            .ok()
            .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
            .and_then(|net| WorkflowNet::try_new(net, p1, p2, Vec::new()).ok())
        });
        let mut contexts = ContextStore::<String>::new();
        let seed = Context::try_new(vec!["unrelated".to_owned()])
            .ok()
            .and_then(|c| contexts.intern(c).ok());
        let empty = contexts.intern(Context::empty()).ok();
        let checked = wf.zip(seed.zip(empty)).and_then(|(wf, (seed_id, empty_id))| {
            let mut forged = symbiote_kernel::ExecutionState::new();
            for (seq, cmd) in [
                (
                    1,
                    symbiote_kernel::Command::StartSession {
                        session: SessionId::const_new::<1>(),
                        workflow: wf,
                        initial_context_id: seed_id,
                        entry_outcome: GuardTag::const_new::<1>(),
                        run_salt: None,
                    },
                ),
                (
                    2,
                    symbiote_kernel::Command::EnterComposite {
                        parent_scope: ROOT_SCOPE_ID,
                        child_scope: ScopeInstanceId::const_new::<2>(),
                        transition: TransitionId::const_new::<1>(),
                        selected_indices: vec![0],
                        entry_context_id: seed_id,
                    },
                ),
            ] {
                drop(
                    forged
                        .apply(symbiote_event_log::Proposal::new(
                            EventId::try_new(1, seq).ok()?,
                            cmd,
                        ))
                        .ok()?,
                );
            }
            let mut store = InMemoryEventLogStore::new();
            for acc in forged.event_log().accepted() {
                store.persist_accepted(acc).ok()?;
            }
            let recovered = Coordinator::recover(
                store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                contexts,
            );
            assert_eq!(
                recovered.err(),
                Some(RuntimeError::Kernel(KernelError::CompositeEntryContextMismatch {
                    expected: Some(empty_id),
                    supplied: seed_id,
                }))
            );
            Some(())
        });
        assert_eq!(checked, Some(()));
    }

    #[derive(Debug, Default, Clone)]
    struct DurableMockWorker {
        session: WorkerSessionSlot,
        in_flight: BTreeSet<JobId>,
        reports: VecDeque<WorkerReport<String>>,
        unacked: Option<WorkerReport<String>>,
        acked: Vec<JobId>,
        cancelled: Vec<JobId>,
    }

    impl WorkerPort<String> for DurableMockWorker {
        fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
            let _ = self.in_flight.insert(job.job_id);
            Ok(())
        }

        fn send_cancel(&mut self, job: JobId, _signal: crate::CancelSignal) {
            self.cancelled.push(job);
        }

        fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
            crate::ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            if let Some(report) = self.unacked.take() {
                return Some(report);
            }
            self.reports.pop_front()
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            if let Some(report) = self.unacked.as_ref() {
                return Some(report.clone());
            }
            let next = self.reports.pop_front()?;
            if matches!(next, WorkerReport::Succeeded { .. } | WorkerReport::Failed { .. }) {
                let _ = self.in_flight.remove(&next.job_id());
            }
            self.unacked = Some(next.clone());
            Some(next)
        }

        fn acknowledge_report(&mut self, job: JobId) {
            if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                self.unacked = None;
                self.acked.push(job);
            }
        }

        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            self.unacked.clone()
        }

        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            if self.unacked.as_ref().is_some_and(|r| r.job_id() == job)
                || self.in_flight.contains(&job)
                || self.reports.iter().any(|r| r.job_id() == job)
            {
                WorkerJobOwnership::Owned
            } else {
                WorkerJobOwnership::Unknown
            }
        }

        impl_unit_retaining_worker_tail!(String);

        fn session_binding(&self) -> Option<SessionBinding> {
            self.session.binding()
        }

        fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
            self.session.bind_or_verify(binding).map_err(WorkerSessionError::AlreadyBound)
        }
    }

    #[test]
    fn crash_after_failed_terminal_report_persist_redelivers_from_durable_worker() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            let mut before = Coordinator::new(
                FailingStore::new(false, false, false),
                InMemoryPatternCatalog::new(),
                DurableMockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            before.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
            // CreateJob(1), SubmitJob(1).
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // Deliver Started, then a refused premature report, then fail persist on Succeeded.
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            before.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["ok".to_owned()],
                expansion: None,
            });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
            assert_eq!(before.worker().acked, vec![j1, j1]);

            // Fail persist_accepted on JobSucceeded: worker MUST NOT be acknowledged.
            before.store_mut().fail_accept = true;
            assert!(matches!(before.tick(), Err(RuntimeError::Store(_))));
            assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
            assert!(before.worker().unacked.is_some());
            assert_eq!(before.worker().acked.len(), 2);

            // Crash and recover with the same worker while store is healthy again.
            let mut durable_store = before.store().inner.clone();
            let _ = &mut durable_store;
            let durable_worker = before.worker().clone();
            let durable_contexts = before.contexts().clone();
            drop(before);

            let mut after = Coordinator::recover(
                durable_store,
                InMemoryPatternCatalog::new(),
                durable_worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                durable_contexts,
            )
            .ok()?;
            assert_eq!(after.worker().job_ownership(j1), WorkerJobOwnership::Owned);
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(after.worker().unacked, None);
            assert_eq!(after.worker().acked.len(), 3);
            assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            assert!(after.view().is_root_exited());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn recovered_coordinator_preserves_owned_running_job_and_marks_unowned_job_in_doubt() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            let mut before = Coordinator::new(
                FailingStore::new(false, false, false),
                InMemoryPatternCatalog::new(),
                DurableMockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            before.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // 1. Recover with worker still owning j1 in flight -> stays Blocked, not InDoubt.
            let mut owned_after = Coordinator::recover(
                before.store().inner.clone(),
                InMemoryPatternCatalog::new(),
                before.worker().clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                before.contexts().clone(),
            )
            .ok()?;
            assert_eq!(owned_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
            assert_eq!(owned_after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

            // 2. Recover with fresh empty worker (WorkerJobOwnership::Unknown) and transient
            //    store fault during MarkInDoubt -> retries and transitions Running -> InDoubt.
            let mut flaky_store = FailingStore::new(false, true, false);
            flaky_store.inner = before.store().inner.clone();
            let mut orphan_after = Coordinator::recover(
                flaky_store,
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                before.contexts().clone(),
            )
            .ok()?;
            assert!(matches!(orphan_after.tick(), Err(RuntimeError::Store(_))));
            assert_eq!(orphan_after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

            orphan_after.store_mut().fail_accept = false;
            let marked = orphan_after.tick().ok()?;
            assert!(matches!(
                marked,
                TickOutcome::Progressed(ref acc)
                    if matches!(acc.payload(), Fact::JobInDoubt { job, .. } if *job == j1)
            ));
            assert_eq!(orphan_after.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
            assert_eq!(orphan_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn recovered_coordinator_reconciles_unowned_cancel_observed_to_cancelled_without_in_doubt() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();

            let mut before = Coordinator::new(
                FailingStore::new(false, false, false),
                InMemoryPatternCatalog::new(),
                DurableMockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            before.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?;
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let cancel_event = before.request_cancel(j1).ok()?.id();
            before
                .worker_mut()
                .reports
                .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));

            // 1. Recover with worker still owning j1 -> stays Blocked in CancelObserved until
            //    worker delivers its own terminal failure report (e.g. TimedOut).
            let mut owned_after = Coordinator::recover(
                before.store().inner.clone(),
                InMemoryPatternCatalog::new(),
                before.worker().clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                before.contexts().clone(),
            )
            .ok()?;
            assert_eq!(owned_after.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
            assert_eq!(
                owned_after.view().job(j1).map(JobRecord::phase),
                Some(JobPhase::CancelObserved)
            );
            owned_after
                .worker_mut()
                .reports
                .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
            let timed_out = owned_after.tick().ok()?;
            assert!(matches!(
                timed_out,
                TickOutcome::Progressed(ref acc)
                    if matches!(
                        acc.payload(),
                        Fact::JobFailed { job, reason: FailureKind::TimedOut, .. } if *job == j1
                    )
            ));
            assert_eq!(owned_after.view().admission_count(), 0);

            // 2. Recover with fresh empty worker (WorkerJobOwnership::Unknown) and transient
            //    store fault -> retries cleanly and emits Fact::JobCancelled directly without
            //    ever entering InDoubt or violating ObservedCancellationForbidsSuccess.
            let mut flaky_store = FailingStore::new(false, true, false);
            flaky_store.inner = before.store().inner.clone();
            let mut orphan_after = Coordinator::recover(
                flaky_store,
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                before.contexts().clone(),
            )
            .ok()?;
            assert!(matches!(orphan_after.tick(), Err(RuntimeError::Store(_))));
            assert_eq!(
                orphan_after.view().job(j1).map(JobRecord::phase),
                Some(JobPhase::CancelObserved)
            );

            orphan_after.store_mut().fail_accept = false;
            let cancelled = orphan_after.tick().ok()?;
            assert!(matches!(
                cancelled,
                TickOutcome::Progressed(ref acc)
                    if matches!(acc.payload(), Fact::JobCancelled { job, .. } if *job == j1)
            ));
            assert_eq!(
                orphan_after.view().job(j1).map(JobRecord::phase),
                Some(JobPhase::Cancelled)
            );
            assert_eq!(orphan_after.view().admission_count(), 0);
            assert!(
                !orphan_after
                    .view()
                    .event_log()
                    .accepted()
                    .iter()
                    .any(|acc| matches!(acc.payload(), Fact::JobInDoubt { .. }))
            );
            assert_eq!(orphan_after.tick().map(|o| o.kind()), Ok(TickKind::Idle));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    mod mark_in_doubt {
        use super::*;

        #[test]
        fn rejects_mark_in_doubt_while_pending_report_or_worker_owns_job() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                // 1. Buffered pending_report (non-owning MockWorker after StoreError).
                let mut coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                // Created job refuses mark_in_doubt via kernel.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(matches!(coord.mark_in_doubt(j1), Err(RuntimeError::Refused { .. })));

                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["buffered".to_owned()],
                    expansion: None,
                });
                coord.store_mut().fail_accept = true;
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                assert!(coord.pending_reports.front().is_some());
                coord.store_mut().fail_accept = false;

                // Must fail closed with PendingWorkerReport so buffered JobSucceeded is preserved.
                assert_eq!(coord.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));

                // 2. Worker-owned job (DurableMockWorker with unpolled JobSucceeded).
                let mut owned_coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    owned_coord
                        .start_session(
                            SessionId::const_new::<2>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                owned_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                owned_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["owned".to_owned()],
                    expansion: None,
                });
                assert_eq!(owned_coord.worker().job_ownership(j1), WorkerJobOwnership::Owned);

                assert_eq!(
                    owned_coord.mark_in_doubt(j1),
                    Err(RuntimeError::WorkerStillOwnsJob(j1))
                );
                assert_eq!(
                    owned_coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::Running)
                );
                assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    owned_coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::Succeeded)
                );
                assert_eq!(owned_coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn blocks_on_pending_dispatch_failure_and_clears_recovered_jobs_after_persist() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                // 1. Pending dispatch failure blocks mark_in_doubt before kernel admission.
                let mut fail_dispatch = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker {
                        reject_dispatch: Some("offline".to_owned()),
                        ..MockWorker::default()
                    },
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    fail_dispatch
                        .start_session(SessionId::const_new::<3>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(fail_dispatch.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(matches!(fail_dispatch.tick(), Err(RuntimeError::Worker(_))));
                assert_eq!(
                    fail_dispatch.mark_in_doubt(j1),
                    Err(RuntimeError::PendingDispatchFailure(j1))
                );

                // 4. Recovered unowned job: store failure rolls back, success clears recovered_jobs
                //    so ReconcileRunning stays Running on subsequent ticks instead of re-entering InDoubt.
                let mut rec_store = FailingStore::new(false, false, false);
                rec_store.inner = fail_dispatch.store().clone();
                rec_store.fail_accept = true;
                let mut recovered = Coordinator::recover(
                    rec_store,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    fail_dispatch.contexts().clone(),
                )
                .ok()?;
                assert!(matches!(recovered.mark_in_doubt(j1), Err(RuntimeError::Store(_))));
                assert_eq!(
                    recovered.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::Submitted)
                );

                recovered.store_mut().fail_accept = false;
                let marked = recovered.mark_in_doubt(j1).ok()?;
                assert!(matches!(marked.payload(), Fact::JobInDoubt { job, .. } if *job == j1));
                assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
                recovered.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
                // If mark_in_doubt failed to clear recovered_jobs, this tick would emit JobInDoubt!
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod retry_job {
        use super::*;

        #[test]
        fn rejects_retry_job_while_pending_report_awaits_flush_and_preserves_reconciliation() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                drop(coord.mark_in_doubt(j1).ok()?);
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<77>());
                let ev_acc = coord.record_retry_evidence(j1, evidence).ok()?;

                // WorkerReport::Reconciled hits transient StoreError and buffers in pending_report.
                coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                coord.store_mut().fail_accept = true;
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                assert!(coord.pending_reports.front().is_some());
                coord.store_mut().fail_accept = false;

                // retry_job must fail closed with PendingWorkerReport without superseding j1
                // or allocating replacement JobId 2.
                assert_eq!(
                    coord.retry_job(j1, ev_acc.id()),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
                assert_eq!(coord.view().job(JobId::const_new::<2>()), None);

                // Flushing pending_report via tick reconciles j1 back to Running and completes.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["reconciled".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_foreign_bound_worker() {
            let checked = (|| -> Option<()> {
                let mut a = make_running_durable_session(SessionId::const_new::<120>(), "goal-a")?;
                let b = make_running_durable_session(SessionId::const_new::<121>(), "goal-b")?;
                let binding_a = a.session_binding()?;
                let binding_b = b.session_binding()?;
                *a.worker_mut() = b.worker().clone();
                assert_eq!(
                    a.retry_job(JobId::const_new::<1>(), EventId::try_new(1, 1).ok()?),
                    Err(RuntimeError::WorkerSessionMismatch {
                        expected: Some(binding_a),
                        actual: binding_b,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod record_retry_evidence {
        use super::*;

        #[test]
        fn rejects_foreign_bound_worker() {
            let checked = (|| -> Option<()> {
                let mut a = make_running_durable_session(SessionId::const_new::<122>(), "goal-a")?;
                let b = make_running_durable_session(SessionId::const_new::<123>(), "goal-b")?;
                let binding_a = a.session_binding()?;
                let binding_b = b.session_binding()?;
                *a.worker_mut() = b.worker().clone();
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<12>());
                assert_eq!(
                    a.record_retry_evidence(JobId::const_new::<1>(), evidence),
                    Err(RuntimeError::WorkerSessionMismatch {
                        expected: Some(binding_a),
                        actual: binding_b,
                    })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn persists_evidence_for_in_doubt_job_and_enforces_preconditions() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                // CreateJob + SubmitJob -> Job 1 is Submitted.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());

                // Non-InDoubt job is refused cleanly by the kernel.
                assert!(matches!(
                    coord.record_retry_evidence(j1, evidence),
                    Err(RuntimeError::Refused { .. })
                ));

                // Mark InDoubt, test store failure rollback, then succeed and retry.
                assert!(coord.mark_in_doubt(j1).is_ok());
                coord.store_mut().fail_accept = true;
                assert!(matches!(
                    coord.record_retry_evidence(j1, evidence),
                    Err(RuntimeError::Store(_))
                ));
                coord.store_mut().fail_accept = false;
                let recorded = coord.record_retry_evidence(j1, evidence).ok()?;
                assert!(matches!(
                    recorded.payload(),
                    Fact::RetryEvidenceRecorded { job, evidence: recorded_ev, .. }
                        if *job == j1 && *recorded_ev == evidence
                ));
                assert_eq!(coord.view().retry_evidence(j1, recorded.id()), Some(&evidence));
                assert!(coord.retry_job(j1, recorded.id()).is_ok());

                // Pending dispatch failure blocks record_retry_evidence until flushed.
                let failing_worker = MockWorker {
                    reject_dispatch: Some("offline".to_owned()),
                    ..MockWorker::default()
                };
                let mut fail_coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    failing_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                let wf2 = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                drop(
                    fail_coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf2,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                assert_eq!(fail_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(matches!(fail_coord.tick(), Err(RuntimeError::Worker(_))));
                assert_eq!(
                    fail_coord.record_retry_evidence(j1, evidence),
                    Err(RuntimeError::PendingDispatchFailure(j1))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_record_retry_evidence_while_pending_report_awaits_flush() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());
                let mut pending_coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    pending_coord
                        .start_session(
                            SessionId::const_new::<2>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(pending_coord.mark_in_doubt(j1).is_ok());
                pending_coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                pending_coord.store_mut().fail_accept = true;
                assert!(matches!(pending_coord.tick(), Err(RuntimeError::Store(_))));
                pending_coord.store_mut().fail_accept = false;
                assert_eq!(
                    pending_coord.record_retry_evidence(j1, evidence),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(
                    pending_coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::InDoubt)
                );
                assert_eq!(pending_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    pending_coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::Running)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        struct OwnedInDoubtWorker {
            reports: VecDeque<WorkerReport<String>>,
            owned_job: Option<JobId>,
        }

        impl WorkerPort<String> for OwnedInDoubtWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                self.owned_job = Some(job.job_id);
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

            fn producer_provenance(
                &self,
                _job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                self.reports.pop_front()
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                self.poll_report()
            }

            fn acknowledge_report(&mut self, _job: JobId) {}

            fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                None
            }

            fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                if self.owned_job == Some(job) {
                    WorkerJobOwnership::Owned
                } else {
                    WorkerJobOwnership::Unknown
                }
            }

            fn session_binding(&self) -> Option<SessionBinding> {
                None
            }

            fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
                Ok(())
            }

            impl_unit_retaining_worker_tail!(String);
        }

        #[test]
        fn rejects_record_retry_evidence_and_retry_job_while_worker_still_owns_job() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<42>());

                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    OwnedInDoubtWorker { reports: VecDeque::new(), owned_job: None },
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Worker reports InDoubt + RetryEvidence while still retaining ownership of j1.
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

                // Direct record_retry_evidence must fail closed without consuming an EventId.
                let events_before = coord.view().event_log().accepted().len();
                let rejected_before = coord.view().event_log().rejected().len();
                assert_eq!(
                    coord.record_retry_evidence(j1, evidence),
                    Err(RuntimeError::WorkerStillOwnsJob(j1))
                );
                assert_eq!(coord.view().event_log().accepted().len(), events_before);
                assert_eq!(coord.view().event_log().rejected().len(), rejected_before);

                // Even after WorkerReport::RetryEvidence persists evidence, retry_job must
                // fail closed while worker still owns j1 without leaking JobId 2.
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
                let TickOutcome::Progressed(ev_acc) = coord.tick().ok()? else {
                    return None;
                };
                assert_eq!(
                    coord.retry_job(j1, ev_acc.id()),
                    Err(RuntimeError::WorkerStillOwnsJob(j1))
                );
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
                assert_eq!(coord.view().job(j2), None);

                // Once worker releases ownership, retry_job succeeds with replacement JobId 2.
                coord.worker_mut().owned_job = None;
                let retried = coord.retry_job(j1, ev_acc.id()).ok()?;
                assert!(matches!(
                    retried.payload(),
                    Fact::JobRetried { superseded, replacement, .. }
                        if *superseded == j1 && *replacement == j2
                ));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Retried));
                assert_eq!(coord.view().job(j2).map(JobRecord::phase), Some(JobPhase::Created));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod request_cancel {
        use super::*;

        #[test]
        fn blocks_request_cancel_while_premature_cancel_ack_refusal_awaits_flush() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

                // Premature CancelAcknowledged hits transient refusal persistence failure.
                let bogus_ev = EventId::try_new(9, 1).ok()?;
                coord.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged {
                    job: j1,
                    cancel_event: bogus_ev,
                });
                coord.store_mut().fail_reject = true;
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                assert!(coord.pending_reports.front().is_some());
                coord.store_mut().fail_reject = false;

                // request_cancel must fail closed without notifying worker or mutating state.
                assert_eq!(coord.request_cancel(j1), Err(RuntimeError::PendingWorkerReport(j1)));
                assert_eq!(coord.worker().cancelled, Vec::new());
                assert_eq!(coord.view().job(j1).map(JobRecord::is_cancel_requested), Some(false));

                // Flushing first preserves the CancelNotRequested refusal, then allows
                // request_cancel and a racing Succeeded report to complete cleanly.
                let expected_refusal =
                    ReportRefusalReason::DomainRejected(KernelError::CancelNotRequested(j1));
                assert!(matches!(
                    coord.tick(),
                    Ok(TickOutcome::ReportRefused { ref reason, .. })
                        if *reason == expected_refusal
                ));
                assert!(coord.request_cancel(j1).is_ok());
                assert_eq!(coord.worker().cancelled, vec![j1]);
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["race-won".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod start_session {
        use super::*;

        #[test]
        fn rejects_dirty_unbound_ordered_worker_before_persisting_session_started() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;
                let mut worker = crate::OrderedWorkerPort::new(DurableMockWorker::default());
                worker.restore_job_seq(JobId::const_new::<1>(), crate::JobReportSeq::INITIAL);

                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                assert_eq!(
                    coord.start_session(SessionId::const_new::<77>(), wf, seed, tag),
                    Err(RuntimeError::DirtyUnboundWorker { expected: None })
                );
                assert!(coord.store().is_empty());
                assert_eq!(coord.contexts().len(), 0);
                assert_eq!(coord.session_binding(), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        struct FailingEnsureSink;
        impl crate::ContextStoreSink<String> for FailingEnsureSink {
            fn persist_context(
                &mut self,
                _id: symbiote_context::ContextId,
                _context: &Context<String>,
            ) -> Result<(), StoreError> {
                Ok(())
            }
            fn ensure_persisted(
                &mut self,
                id: symbiote_context::ContextId,
                _context: &Context<String>,
            ) -> Result<(), StoreError> {
                Err(StoreError::ContextIntegrity(
                    crate::StoreContextIntegrityError::MissingDurableContext(id),
                ))
            }
        }

        struct RejectBindWorker;
        impl WorkerPort<String> for RejectBindWorker {
            fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
                Ok(())
            }
            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}
            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                None
            }
            fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                None
            }
            fn acknowledge_report(&mut self, _job: JobId) {}
            fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                None
            }
            fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
                WorkerJobOwnership::Unknown
            }
            fn session_binding(&self) -> Option<SessionBinding> {
                None
            }
            fn producer_provenance(
                &self,
                _job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }
            fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
                Err(WorkerSessionError::DirtyUnbound)
            }
            impl_unit_retaining_worker_tail!(String);
        }

        #[test]
        fn propagates_snapshot_load_post_start_bind_and_ensure_persisted_errors() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();

                // 1. Failing load_snapshot during fresh-start check propagates StoreError.
                let mut load_fail = Coordinator::new(
                    FailingStore::new(true, false, false),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert!(matches!(
                    load_fail.start_session(
                        SessionId::const_new::<110>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    ),
                    Err(RuntimeError::Store(_))
                ));

                // 2. Failing ensure_persisted during intern_and_persist_context propagates StoreError.
                let mut sink_fail = Coordinator::with_context_sink(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                    FailingEnsureSink,
                );
                assert!(matches!(
                    sink_fail.start_session(
                        SessionId::const_new::<111>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    ),
                    Err(RuntimeError::Store(_))
                ));

                // 3. Failing post-start bind_session returns DirtyUnboundWorker.
                let mut bind_fail = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    RejectBindWorker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert!(matches!(
                    bind_fail.start_session(
                        SessionId::const_new::<112>(),
                        wf,
                        Context::empty(),
                        tag,
                    ),
                    Err(RuntimeError::DirtyUnboundWorker { expected: Some(_) })
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn blocks_start_session_while_pre_start_report_refusal_awaits_flush() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.store_mut().fail_reject = true;
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                coord.store_mut().fail_reject = false;

                assert_eq!(
                    coord.start_session(
                        SessionId::const_new::<1>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    ),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(coord.view().session_id(), None);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert!(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn start_session_rejects_non_empty_store_even_after_unstarted_refusal() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;

                let mut first = make_coordinator(1);
                drop(
                    first
                        .start_session(SessionId::const_new::<1>(), wf.clone(), seed.clone(), tag)
                        .ok()?,
                );
                let existing_store = first.store().clone();

                let mut fresh = Coordinator::new(
                    existing_store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                // Record a rejected worker report on the unstarted coordinator so
                // `log.rejected()` becomes non-empty while `log.is_empty()` stays true.
                fresh
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Started { job: JobId::const_new::<99>() });
                assert_eq!(fresh.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert!(!fresh.view().event_log().rejected().is_empty());

                // Fresh start_session must STILL detect the unseen accepted history in store.
                assert_eq!(
                    fresh
                        .start_session(SessionId::const_new::<2>(), wf.clone(), seed.clone(), tag,),
                    Err(RuntimeError::StoreNotEmpty)
                );

                // Rejected-only store seeded with 1:1 must NOT bypass StoreNotEmpty even when
                // an unstarted fresh coordinator duplicates rejected 1:1 via request_cancel first.
                let mut rej_only = InMemoryEventLogStore::new();
                rej_only.persist_rejected(EventId::try_new(1, 1).ok()?, "prior").ok()?;
                let mut fresh_rej = Coordinator::new(
                    rej_only,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert!(matches!(
                    fresh_rej.request_cancel(JobId::const_new::<99>()),
                    Err(RuntimeError::Refused { id, .. }) if id == EventId::try_new(1, 1).ok()?
                ));
                assert_eq!(
                    fresh_rej.start_session(SessionId::const_new::<1>(), wf, seed, tag),
                    Err(RuntimeError::StoreNotEmpty)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    pub(in crate::coordinator) mod recover {
        use super::*;

        #[test]
        fn acknowledges_retained_versionless_pattern_ref_when_catalog_advances_v1_to_v2() {
            let checked = (|| -> Option<()> {
                let wf =
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                        .ok()?;
                let wf_v1 = sequence(vec![CapabilityId::const_new::<10>()]).ok()?;
                let wf_v2 = sequence(vec![CapabilityId::const_new::<20>()]).ok()?;
                let pid = symbiote_atlas::PatternId::try_new("pat/expand".to_owned()).ok()?;
                let (v1, v2) = (
                    symbiote_atlas::PatternVersion::const_new::<1>(),
                    symbiote_atlas::PatternVersion::const_new::<2>(),
                );
                let (tag, j1) = (GuardTag::const_new::<1>(), JobId::const_new::<1>());
                let mut catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                catalog.register(symbiote_atlas::Pattern::new(pid.clone(), v1, wf_v1)).ok()?;

                let mut before = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    catalog.clone(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                before
                    .start_session(SessionId::const_new::<901>(), wf, Context::empty(), tag)
                    .ok()?;
                for _ in 0..2 {
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let report_v1_ref = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok-v1".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: pid.clone(),
                        version: None,
                    }),
                };
                before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                before.worker_mut().reports.push_back(report_v1_ref.clone());
                for _ in 0..2 {
                    assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }

                let succeeded_ev = before.store().accepted().iter().find(
                    |ev| matches!(ev.payload(), Fact::JobSucceeded { job, .. } if job == &j1),
                )?;
                assert_eq!(
                    before.store().accepted_report_metadata(succeeded_ev.id())?.resolved_pattern,
                    Some((pid.clone(), v1))
                );

                // Pattern advances to v2 before crash recovery.
                catalog
                    .register(symbiote_atlas::Pattern::new(pid.clone(), v2, wf_v2.clone()))
                    .ok()?;
                let recover_with = |cat, unacked| {
                    Coordinator::recover(
                        before.store().clone(),
                        cat,
                        DurableMockWorker {
                            session: before.worker().session,
                            unacked: Some(unacked),
                            ..DurableMockWorker::default()
                        },
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        before.contexts().clone(),
                    )
                    .ok()
                };

                let after = recover_with(catalog.clone(), report_v1_ref.clone())?;
                assert_eq!(after.worker().unacked, None);
                assert_eq!(after.worker().acked, vec![j1]);
                assert_eq!(after.view().event_log().rejected().len(), 0);

                // Spoofed explicit v2 PatternRef fails closed and is NOT auto-acknowledged.
                let spoofed_after = recover_with(
                    catalog,
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok-v1".to_owned()],
                        expansion: Some(ExpansionProposal::PatternRef {
                            id: pid.clone(),
                            version: Some(v2),
                        }),
                    },
                )?;
                assert!(spoofed_after.worker().unacked.is_some());

                // Catalog missing historical v1 also fails closed.
                let mut v2_only_catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                v2_only_catalog.register(symbiote_atlas::Pattern::new(pid, v2, wf_v2)).ok()?;
                let missing_v1_after = recover_with(v2_only_catalog, report_v1_ref)?;
                assert!(missing_v1_after.worker().unacked.is_some());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn redelivers_outstanding_cancels_and_skips_observed_or_terminal_jobs() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                // 1. Running job with persisted CancelRequested -> recover redelivers send_cancel.
                let mut before = make_coordinator(1);
                drop(
                    before
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                drop(before.request_cancel(j1).ok()?);

                let recovered = Coordinator::recover(
                    before.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;
                assert_eq!(recovered.worker().cancelled, vec![j1]);

                // 2. While CancelObserved or Cancelled is persisted, recover STILL redelivers
                //    send_cancel so a retained pre-cancel worker snapshot cannot execute
                //    queued work; once Succeeded wins a cancel race, send_cancel is skipped.
                let cancel_event = before.view().cancel_requested_event(j1)?;
                before
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    before.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::CancelObserved)
                );
                let recovered_observed = Coordinator::recover(
                    before.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;
                assert_eq!(recovered_observed.worker().cancelled, vec![j1]);

                before
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled });
                assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
                let recovered_cancelled = Coordinator::recover(
                    before.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;
                assert_eq!(recovered_cancelled.worker().cancelled, vec![j1]);

                // 3. Submitted job with persisted CancelRequested also redelivers send_cancel.
                let mut sub_before = make_coordinator(1);
                drop(
                    sub_before
                        .start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(sub_before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(sub_before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                drop(sub_before.request_cancel(j1).ok()?);
                let recovered_sub = Coordinator::recover(
                    sub_before.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    sub_before.contexts().clone(),
                )
                .ok()?;
                assert_eq!(recovered_sub.worker().cancelled, vec![j1]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn worker_mut_replacement_redelivers_outstanding_cancels_before_polling() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();

                let mut coord = make_running_durable_session(SessionId::const_new::<61>(), "g")?;
                let pre_cancel_worker = coord.worker().clone();
                drop(coord.request_cancel(j1).ok()?);
                assert_eq!(coord.worker().cancelled, vec![j1]);

                // Swapping in a retained pre-cancel worker from the same Session must
                // redeliver send_cancel at the start of tick before polling queued work.
                *coord.worker_mut() = pre_cancel_worker;
                assert_eq!(coord.worker().cancelled, Vec::new());
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(coord.worker().cancelled, vec![j1]);

                // Subsequent tick without another worker_mut does not resend cancel.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(coord.worker().cancelled, vec![j1]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn recovers_unacknowledged_worker_report_into_direct_command_guard() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<21>());
                let mut coord = make_running_durable_session(SessionId::const_new::<62>(), "g")?;
                let bogus_ev = EventId::try_new(9, 1).ok()?;
                coord.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged {
                    job: j1,
                    cancel_event: bogus_ev,
                });
                // Simulate poll_durable_report succeeded before crash/persist failure.
                assert_eq!(
                    coord.worker_mut().poll_durable_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev })
                );

                // Direct command guard detects unacknowledged report even when pending_report is None.
                assert_eq!(coord.request_cancel(j1), Err(RuntimeError::PendingWorkerReport(j1)));

                // Recovering with the retained worker re-seeds pending_report and blocks
                // direct commands ahead of the first recovered tick.
                let mut recovered = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::new(),
                    coord.worker().clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert_eq!(
                    recovered.request_cancel(j1),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(recovered.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
                assert_eq!(
                    recovered.record_retry_evidence(j1, evidence),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(
                    recovered.retry_job(j1, EventId::try_new(1, 1).ok()?),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert!(recovered.request_cancel(j1).is_ok());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconciles_already_persisted_cancel_ack_and_terminal_reports_on_recovery() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();

                // 1. Crash window between persisting CancelAcknowledged and calling
                //    acknowledge_report: recovery acknowledges CancelAcknowledged cleanly
                //    so next tick processes queued Failed(Cancelled) with zero refusals.
                let mut c1 = make_running_durable_session(SessionId::const_new::<63>(), "g1")?;
                let cancel_event = c1.request_cancel(j1).ok()?.id();
                c1.worker_mut()
                    .reports
                    .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
                c1.worker_mut()
                    .reports
                    .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled });
                let mut worker_before_ack = c1.worker().clone();
                assert_eq!(
                    worker_before_ack.poll_durable_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event })
                );
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c1.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));

                let mut rec1 = Coordinator::recover(
                    c1.store().clone(),
                    InMemoryPatternCatalog::new(),
                    worker_before_ack,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c1.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec1.worker().unacknowledged_report(), None);
                assert_eq!(rec1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec1.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
                assert_eq!(rec1.store().rejected_reasons(), &[]);

                // 2. Crash window between persisting JobSucceeded and acknowledge_report.
                let mut c2 = make_running_durable_session(SessionId::const_new::<64>(), "g2")?;
                let succ = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["done".to_owned()],
                    expansion: None,
                };
                c2.worker_mut().reports.push_back(succ.clone());
                let mut w2_before_ack = c2.worker().clone();
                assert_eq!(w2_before_ack.poll_durable_report(), Some(succ));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let mut rec2 = Coordinator::recover(
                    c2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w2_before_ack,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c2.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec2.worker().unacknowledged_report(), None);
                assert_eq!(rec2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                assert_eq!(rec2.store().rejected_reasons(), &[]);

                // 3. Crash window between persisting JobFailed(TimedOut) and acknowledge_report.
                let mut c3 = make_running_durable_session(SessionId::const_new::<65>(), "g3")?;
                let failed = WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut };
                c3.worker_mut().reports.push_back(failed.clone());
                let mut w3_before_ack = c3.worker().clone();
                assert_eq!(w3_before_ack.poll_durable_report(), Some(failed));
                assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let mut rec3 = Coordinator::recover(
                    c3.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w3_before_ack,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c3.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec3.worker().unacknowledged_report(), None);
                assert_eq!(rec3.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                assert_eq!(rec3.store().rejected_reasons(), &[]);

                // 4. Stale mismatched report (CancelAcknowledged after JobSucceeded) is NOT
                //    auto-acknowledged and still surfaces as ReportRefused.
                let mut w2_stale = c2.worker().clone();
                let bogus_ev = EventId::try_new(9, 2).ok()?;
                w2_stale.reports.push_back(WorkerReport::CancelAcknowledged {
                    job: j1,
                    cancel_event: bogus_ev,
                });
                assert_eq!(
                    w2_stale.poll_durable_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev })
                );
                let mut rec_stale = Coordinator::recover(
                    c2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w2_stale,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c2.contexts().clone(),
                )
                .ok()?;
                assert!(rec_stale.worker().unacknowledged_report().is_some());
                assert_eq!(rec_stale.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconciles_validation_rejected_success_and_worker_mut_hot_swap() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();

                // Crash window after Succeeded translated to JobFailed(ValidationRejected)
                // (missing PatternRef) before acknowledge_report.
                let mut c5 = make_running_durable_session(SessionId::const_new::<66>(), "g5")?;
                let missing_ref = ExpansionProposal::PatternRef {
                    id: PatternId::try_new("missing/ref".to_owned()).ok()?,
                    version: None,
                };
                let invalid_succ = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["bad".to_owned()],
                    expansion: Some(missing_ref),
                };
                c5.worker_mut().reports.push_back(invalid_succ.clone());
                let mut w5_before_ack = c5.worker().clone();
                assert_eq!(w5_before_ack.poll_durable_report(), Some(invalid_succ));
                assert_eq!(c5.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c5.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

                // Unsequenced fresh recovery MUST fail closed without exact original-report
                // evidence (never auto-acknowledge ValidationRejected on digest alone).
                let mut rec5 = Coordinator::recover(
                    c5.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w5_before_ack.clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c5.contexts().clone(),
                )
                .ok()?;
                assert!(rec5.worker().unacknowledged_report().is_some());
                assert_eq!(rec5.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(rec5.store().rejected_reasons().len(), 1);

                // Hot-swapping a crash-before-ack worker via worker_mut retains exact in-memory
                // original-report evidence and reconciles cleanly with zero refusals.
                *c5.worker_mut() = w5_before_ack;
                assert_eq!(c5.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                assert_eq!(c5.worker().unacknowledged_report(), None);
                assert_eq!(c5.store().rejected_reasons(), &[]);

                // Distinct valid stale Succeeded after ValidationRejected must NOT be
                // silently acknowledged on recovery; it must surface as ReportRefused.
                let mut w5_stale_valid = c5.worker().clone();
                let stale_valid = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                };
                w5_stale_valid.reports.push_back(stale_valid.clone());
                assert_eq!(w5_stale_valid.poll_durable_report(), Some(stale_valid));
                let mut rec_stale_valid = Coordinator::recover(
                    c5.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w5_stale_valid,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c5.contexts().clone(),
                )
                .ok()?;
                assert!(rec_stale_valid.worker().unacknowledged_report().is_some());
                assert_eq!(rec_stale_valid.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(rec_stale_valid.store().rejected_reasons().len(), 1);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconciles_only_exact_pattern_ref_expansion_on_recovery() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let mut catalog = InMemoryPatternCatalog::new();
                let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
                let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
                let child_a = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
                let child_b = sequence(vec![CapabilityId::const_new::<3>()]).ok()?;
                catalog
                    .register(Pattern::new(
                        pid_a.clone(),
                        PatternVersion::const_new::<1>(),
                        child_a,
                    ))
                    .ok()?;
                catalog
                    .register(Pattern::new(
                        pid_b.clone(),
                        PatternVersion::const_new::<1>(),
                        child_b,
                    ))
                    .ok()?;

                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    catalog.clone(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<67>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let succ_a = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef { id: pid_a, version: None }),
                };
                coord.worker_mut().reports.push_back(succ_a.clone());
                let mut w_same = coord.worker().clone();
                assert_eq!(w_same.poll_durable_report(), Some(succ_a));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Exact matching PatternRef reconciles cleanly with zero refusals.
                let rec_same = Coordinator::recover(
                    coord.store().clone(),
                    catalog.clone(),
                    w_same,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec_same.worker().unacknowledged_report(), None);

                // Distinct PatternRef (pat/b != pat/a) is NOT auto-acknowledged and refuses.
                let mut w_diff = coord.worker().clone();
                let succ_b = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef { id: pid_b, version: None }),
                };
                w_diff.reports.push_back(succ_b.clone());
                assert_eq!(w_diff.poll_durable_report(), Some(succ_b));
                let mut rec_diff = Coordinator::recover(
                    coord.store().clone(),
                    catalog,
                    w_diff,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert!(rec_diff.worker().unacknowledged_report().is_some());
                assert_eq!(rec_diff.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn distinguishes_identical_workflow_pattern_refs_and_inline_on_recovery() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let mut catalog = InMemoryPatternCatalog::new();
                let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
                let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
                let shared_child = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
                catalog
                    .register(Pattern::new(
                        pid_a.clone(),
                        PatternVersion::const_new::<1>(),
                        shared_child.clone(),
                    ))
                    .ok()?;
                catalog
                    .register(Pattern::new(
                        pid_b.clone(),
                        PatternVersion::const_new::<1>(),
                        shared_child.clone(),
                    ))
                    .ok()?;

                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    catalog.clone(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<68>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let succ_a = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef { id: pid_a, version: None }),
                };
                coord.worker_mut().reports.push_back(succ_a);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // pat/b resolves to the identical workflow, yet must NOT be auto-acknowledged.
                for mismatch in [
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: Some(ExpansionProposal::PatternRef {
                            id: pid_b.clone(),
                            version: None,
                        }),
                    },
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: Some(ExpansionProposal::Inline(shared_child.clone())),
                    },
                ] {
                    let mut w_other = coord.worker().clone();
                    w_other.reports.push_back(mismatch.clone());
                    assert_eq!(w_other.poll_durable_report(), Some(mismatch));
                    let mut rec = Coordinator::recover(
                        coord.store().clone(),
                        catalog.clone(),
                        w_other,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        coord.contexts().clone(),
                    )
                    .ok()?;
                    assert!(rec.worker().unacknowledged_report().is_some());
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn distinguishes_validation_rejected_causes_and_recognizes_context_sink_fallback() {
            struct PermanentOversizeSink {
                reject_non_empty: bool,
            }

            impl crate::event_store::ContextStoreSink<String> for PermanentOversizeSink {
                fn persist_context(
                    &mut self,
                    _id: symbiote_context::ContextId,
                    context: &Context<String>,
                ) -> Result<(), StoreError> {
                    if self.reject_non_empty && !context.items().is_empty() {
                        return Err(StoreError::RecordTooLarge { actual: 9999, limit: 1024 });
                    }
                    Ok(())
                }
            }

            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();

                // 1. Distinct missing PatternRefs must not match each other's ValidationRejected.
                let mut c1 = make_running_durable_session(SessionId::const_new::<69>(), "v1")?;
                let missing_a = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["bad".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: PatternId::try_new("missing/a".to_owned()).ok()?,
                        version: None,
                    }),
                };
                let missing_b = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["bad".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: PatternId::try_new("missing/b".to_owned()).ok()?,
                        version: None,
                    }),
                };
                c1.worker_mut().reports.push_back(missing_a);
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let mut w_other_missing = c1.worker().clone();
                w_other_missing.reports.push_back(missing_b.clone());
                assert_eq!(w_other_missing.poll_durable_report(), Some(missing_b));
                let mut rec_other = Coordinator::recover(
                    c1.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w_other_missing,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c1.contexts().clone(),
                )
                .ok()?;
                assert!(rec_other.worker().unacknowledged_report().is_some());
                assert_eq!(rec_other.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                // 2. Permanent context-sink RecordTooLarge fallback IS recognized on recovery.
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut c2 = Coordinator::with_context_sink(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                    PermanentOversizeSink { reject_non_empty: true },
                );
                drop(
                    c2.start_session(SessionId::const_new::<70>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c2.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let oversized_succ = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["too-large".to_owned()],
                    expansion: None,
                };
                c2.worker_mut().reports.push_back(oversized_succ.clone());
                let mut w_before_ack = c2.worker().clone();
                assert_eq!(w_before_ack.poll_durable_report(), Some(oversized_succ));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c2.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

                // Unsequenced fresh recovery fails closed without exact original-report evidence.
                let mut rec_perm = Coordinator::recover_with_context_sink(
                    c2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w_before_ack.clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c2.contexts().clone(),
                    PermanentOversizeSink { reject_non_empty: false },
                )
                .ok()?;
                assert!(rec_perm.worker().unacknowledged_report().is_some());
                assert_eq!(rec_perm.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                // Same-process hot-swap retains exact in-memory report evidence and auto-acks.
                *c2.worker_mut() = w_before_ack;
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                assert_eq!(c2.worker().unacknowledged_report(), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconciles_persisted_started_and_reconciled_idempotently() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

                // 1. Crash after persisting JobRunning (Started) + CancelRequested before ack.
                let mut c1 = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    c1.start_session(SessionId::const_new::<68>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c1.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                let mut w1_unacked = c1.worker().clone();
                assert_eq!(
                    w1_unacked.poll_durable_report(),
                    Some(WorkerReport::Started { job: j1 })
                );
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                drop(c1.request_cancel(j1).ok()?);
                let rec1 = Coordinator::recover(
                    c1.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w1_unacked,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c1.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec1.worker().unacknowledged_report(), None);
                assert_eq!(rec1.store().rejected_reasons(), &[]);

                // 2. Crash after Reconciled (InDoubt -> Running): Reconciled reconciles
                //    idempotently, while stale Started is NOT auto-acknowledged.
                let mut c2 = make_running_durable_session(SessionId::const_new::<69>(), "g")?;
                c2.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c2.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                let mut w3_rec = c2.worker().clone();
                assert_eq!(
                    w3_rec.poll_durable_report(),
                    Some(WorkerReport::Reconciled { job: j1 })
                );
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let rec3 = Coordinator::recover(
                    c2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w3_rec,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c2.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec3.worker().unacknowledged_report(), None);

                let mut w3_stale_started = c2.worker().clone();
                w3_stale_started.reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(
                    w3_stale_started.poll_durable_report(),
                    Some(WorkerReport::Started { job: j1 })
                );
                let mut rec3_stale = Coordinator::recover(
                    c2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w3_stale_started,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c2.contexts().clone(),
                )
                .ok()?;
                assert!(rec3_stale.worker().unacknowledged_report().is_some());
                assert_eq!(rec3_stale.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reconciles_persisted_retry_evidence_idempotently() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let mut c2 = make_running_durable_session(SessionId::const_new::<70>(), "g")?;
                c2.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let ev1 = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                let ev2 = RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<2>());
                c2.worker_mut()
                    .reports
                    .push_back(WorkerReport::RetryEvidence { job: j1, evidence: ev1 });
                let mut w2_same = c2.worker().clone();
                assert_eq!(
                    w2_same.poll_durable_report(),
                    Some(WorkerReport::RetryEvidence { job: j1, evidence: ev1 })
                );
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let count_before = c2.view().event_log().accepted().len();

                // Identical RetryEvidence reconciles without duplicating Fact::RetryEvidenceRecorded.
                let rec2_same = Coordinator::recover(
                    c2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w2_same,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c2.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec2_same.worker().unacknowledged_report(), None);
                assert_eq!(rec2_same.view().event_log().accepted().len(), count_before);

                // Distinct RetryEvidence is NOT auto-acknowledged and still records cleanly.
                let mut w2_diff = c2.worker().clone();
                w2_diff.reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence: ev2 });
                assert_eq!(
                    w2_diff.poll_durable_report(),
                    Some(WorkerReport::RetryEvidence { job: j1, evidence: ev2 })
                );
                let mut rec2_diff = Coordinator::recover(
                    c2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w2_diff,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c2.contexts().clone(),
                )
                .ok()?;
                assert!(rec2_diff.worker().unacknowledged_report().is_some());
                assert_eq!(rec2_diff.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_dirty_unbound_worker_on_start_session_tick_and_recover() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                // Dirty unbound worker holding an unacknowledged report from foreign work.
                let mut dirty = DurableMockWorker::default();
                dirty.reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["foreign".to_owned()],
                    expansion: None,
                });
                assert!(dirty.poll_durable_report().is_some());
                assert_eq!(dirty.session_binding(), None);

                // Unstarted Coordinator rejects both tick and start_session without writing EventLogStore.
                let mut unstarted = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    dirty.clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                assert_eq!(
                    unstarted.tick(),
                    Err(RuntimeError::DirtyUnboundWorker { expected: None })
                );
                assert_eq!(
                    unstarted.start_session(
                        SessionId::const_new::<70>(),
                        wf,
                        Context::empty(),
                        tag,
                    ),
                    Err(RuntimeError::DirtyUnboundWorker { expected: None })
                );
                assert_eq!(unstarted.store().accepted(), []);
                assert_eq!(unstarted.worker().session_binding(), None);

                // Coordinator::recover rejects dirty unbound worker with expected SessionBinding.
                let running = make_running_durable_session(SessionId::const_new::<71>(), "g")?;
                let expected = running.session_binding()?;
                let rec_err = Coordinator::recover(
                    running.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    dirty,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    running.contexts().clone(),
                );
                assert_eq!(
                    rec_err.err(),
                    Some(RuntimeError::DirtyUnboundWorker { expected: Some(expected) })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_cross_session_worker_across_recover_worker_mut_and_unstarted_coord() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                // Exercise both distinct SessionIds (41 vs 42) and equal SessionIds (42 vs 42)
                // with different initial Contexts.
                for session_a in [SessionId::const_new::<41>(), SessionId::const_new::<42>()] {
                    let mut a = make_running_durable_session(session_a, "goal-A")?;
                    a.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["result-A".to_owned()],
                        expansion: None,
                    });
                    assert!(matches!(
                        a.worker_mut().poll_durable_report(),
                        Some(WorkerReport::Succeeded { job, .. }) if job == j1
                    ));
                    let binding_a = a.session_binding()?;
                    assert_eq!(a.worker().session_binding(), Some(binding_a));

                    let mut b =
                        make_running_durable_session(SessionId::const_new::<42>(), "goal-B")?;
                    drop(b.request_cancel(j1).ok()?);
                    let binding_b = b.session_binding()?;
                    assert_ne!(binding_a, binding_b);

                    let foreign_worker = a.worker().clone();
                    let expected_mismatch = RuntimeError::WorkerSessionMismatch {
                        expected: Some(binding_b),
                        actual: binding_a,
                    };
                    let mismatch = Coordinator::recover(
                        b.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        foreign_worker.clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                    );
                    assert_eq!(mismatch.err(), Some(expected_mismatch.clone()));

                    let mut b_rec = Coordinator::recover(
                        b.store().clone(),
                        InMemoryPatternCatalog::new(),
                        DurableMockWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        b.contexts().clone(),
                    )
                    .ok()?;
                    *b_rec.worker_mut() = foreign_worker.clone();
                    assert_eq!(b_rec.tick(), Err(expected_mismatch.clone()));
                    assert_eq!(b_rec.request_cancel(j1), Err(expected_mismatch.clone()));
                    assert_eq!(b_rec.mark_in_doubt(j1), Err(expected_mismatch));
                    assert!(b_rec.worker().unacked.is_some());
                    assert_eq!(b_rec.worker().acked, vec![j1]);
                    assert_eq!(b_rec.worker().cancelled, Vec::new());

                    let mut unstarted = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        foreign_worker.clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    let expected_unstarted =
                        RuntimeError::WorkerSessionMismatch { expected: None, actual: binding_a };
                    assert_eq!(unstarted.tick(), Err(expected_unstarted.clone()));
                    assert_eq!(
                        unstarted.start_session(
                            SessionId::const_new::<99>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        ),
                        Err(expected_unstarted)
                    );

                    let mut a_rec = Coordinator::recover(
                        a.store().clone(),
                        InMemoryPatternCatalog::new(),
                        foreign_worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        a.contexts().clone(),
                    )
                    .ok()?;
                    assert_eq!(a_rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    assert_eq!(a_rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                    assert_eq!(a_rec.worker().acked, vec![j1, j1]);
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug, Clone)]
        pub(in crate::coordinator) struct EqCountingItem {
            value: u32,
            eq_count: std::sync::Arc<core::sync::atomic::AtomicUsize>,
        }

        impl PartialEq for EqCountingItem {
            fn eq(&self, other: &Self) -> bool {
                self.eq_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                self.value == other.value
            }
        }

        impl Eq for EqCountingItem {}

        impl core::hash::Hash for EqCountingItem {
            fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                self.value.hash(state);
            }
        }

        impl symbiote_context::ContextItemBytes for EqCountingItem {
            fn context_item_bytes(&self) -> usize {
                core::mem::size_of::<u32>()
            }

            fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                self.value.feed_canonical_bytes(sink);
            }
        }

        #[derive(Debug, Default)]
        pub(in crate::coordinator) struct EqCountingWorker {
            pub(in crate::coordinator) dispatched: Vec<DispatchedJob<EqCountingItem>>,
            reports: VecDeque<WorkerReport<EqCountingItem>>,
        }

        impl WorkerPort<EqCountingItem> for EqCountingWorker {
            fn dispatch(&mut self, job: DispatchedJob<EqCountingItem>) -> Result<(), WorkerError> {
                self.dispatched.push(job);
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

            fn producer_provenance(
                &self,
                _job: &DispatchedJob<EqCountingItem>,
            ) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<EqCountingItem>> {
                self.reports.pop_front()
            }

            impl_unit_stateless_worker_tail!(EqCountingItem);
        }

        fn build_prefix_fork_join_workflow(
            prefix_steps: usize,
        ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
            let mut places = Vec::new();
            let mut transitions = Vec::new();
            let mut next_place = 1u16;
            let mut next_tr = 1u16;
            let mut alloc_place = || -> Option<PlaceId> {
                let p = PlaceId::try_from_u16(next_place)?;
                next_place = next_place.checked_add(1)?;
                places.push(p);
                Some(p)
            };
            let mut alloc_tr = || -> Option<TransitionId> {
                let t = TransitionId::try_from_u16(next_tr)?;
                next_tr = next_tr.checked_add(1)?;
                Some(t)
            };
            let p_entry = alloc_place()?;
            let mut cursor = p_entry;
            for _ in 0..prefix_steps {
                let p_next = alloc_place()?;
                let tr_id = alloc_tr()?;
                let tr = Transition::try_atomic(
                    tr_id,
                    vec![InputPort::dependency(cursor, None)],
                    vec![p_next],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                transitions.push(tr);
                cursor = p_next;
            }
            let p_left_in = alloc_place()?;
            let p_right_in = alloc_place()?;
            let p_left_out = alloc_place()?;
            let p_right_out = alloc_place()?;
            let p_exit = alloc_place()?;
            let fork_tr = Transition::try_atomic(
                alloc_tr()?,
                vec![InputPort::dependency(cursor, None)],
                vec![p_left_in, p_right_in],
                CapabilityId::const_new::<1>(),
            )
            .ok()?;
            let left_tr = Transition::try_atomic(
                alloc_tr()?,
                vec![InputPort::dependency(p_left_in, None)],
                vec![p_left_out],
                CapabilityId::const_new::<2>(),
            )
            .ok()?;
            let right_tr = Transition::try_atomic(
                alloc_tr()?,
                vec![InputPort::dependency(p_right_in, None)],
                vec![p_right_out],
                CapabilityId::const_new::<3>(),
            )
            .ok()?;
            let join_tr = Transition::try_atomic(
                alloc_tr()?,
                vec![
                    InputPort::dependency(p_left_out, None),
                    InputPort::dependency(p_right_out, None),
                ],
                vec![p_exit],
                CapabilityId::const_new::<4>(),
            )
            .ok()?;
            transitions.extend([fork_tr, left_tr, right_tr, join_tr]);
            let net = PetriNet::try_new(places, transitions).ok()?;
            WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok()
        }

        pub(in crate::coordinator) fn run_prefix_fork_join_to_created_join(
            prefix_steps: usize,
        ) -> Option<(
            InMemoryEventLogStore,
            ContextStore<EqCountingItem>,
            JobId,
            std::sync::Arc<core::sync::atomic::AtomicUsize>,
        )> {
            let eq_count = std::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
            let wf = build_prefix_fork_join_workflow(prefix_steps)?;
            let tag = GuardTag::const_new::<1>();
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                EqCountingWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ContextStore::<EqCountingItem>::new(),
            );
            let seed = Context::try_new(vec![EqCountingItem {
                value: 0,
                eq_count: std::sync::Arc::clone(&eq_count),
            }])
            .ok()?;
            drop(coord.start_session(SessionId::const_new::<91>(), wf, seed, tag).ok()?);
            let total_pre_join_jobs = prefix_steps + 3;
            let mut next_val = 1u32;
            let mut dispatched_idx = 0usize;
            for _ in 0..(total_pre_join_jobs * 4) {
                if coord.worker().dispatched.len() > dispatched_idx {
                    let job = coord.worker().dispatched[dispatched_idx].job_id;
                    dispatched_idx += 1;
                    let item = EqCountingItem {
                        value: next_val,
                        eq_count: std::sync::Arc::clone(&eq_count),
                    };
                    next_val += 1;
                    coord.worker_mut().reports.push_back(WorkerReport::Started { job });
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job,
                        outcome: tag,
                        context_delta: vec![item],
                        expansion: None,
                    });
                }
                drop(coord.tick().ok()?);
            }
            // One more tick creates the 2-branch join job without dispatching it yet.
            let join_job = loop {
                let out = coord.tick().ok()?;
                if let TickOutcome::Progressed(acc) = out
                    && let Fact::JobCreated { job, .. } = acc.payload()
                    && job.as_u64() > u64::try_from(total_pre_join_jobs).ok()?
                {
                    break *job;
                }
            };
            Some((coord.store().clone(), coord.contexts().clone(), join_job, eq_count))
        }

        #[test]
        fn retains_verified_provenance_cache_across_recovery() {
            let checked = (|| -> Option<()> {
                let (store, contexts, join_job, eq_count) =
                    run_prefix_fork_join_to_created_join(3)?;
                let mut recovered = Coordinator::recover(
                    store,
                    InMemoryPatternCatalog::new(),
                    EqCountingWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    contexts,
                )
                .ok()?;

                eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(eq_count.load(core::sync::atomic::Ordering::SeqCst), 0);
                let dispatched = recovered.worker().dispatched.first()?;
                assert_eq!(dispatched.job_id, join_job);
                let recovered_input = dispatched.input.context().clone();

                let unchecked = symbiote_kernel::ExecutionState::replay(
                    recovered.view().event_log().accepted(),
                )
                .ok()?;
                eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
                let unchecked_input =
                    unchecked.derive_effective_input(join_job, recovered.contexts()).ok()?;
                assert!(eq_count.load(core::sync::atomic::Ordering::SeqCst) > 0);
                assert_eq!(recovered_input, *unchecked_input.context());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn preserves_error_precedence_for_valid_conflict_structural_error_and_tampered_context() {
            struct StaticSnapshotStore(EventLogSnapshot);

            impl EventLogStore for StaticSnapshotStore {
                fn persist_accepted(
                    &mut self,
                    _event: &symbiote_event_log::Accepted<Fact>,
                ) -> Result<(), StoreError> {
                    Ok(())
                }

                fn persist_rejected(
                    &mut self,
                    _event_id: EventId,
                    _reason: &str,
                ) -> Result<(), StoreError> {
                    Ok(())
                }

                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    Ok(self.0.clone())
                }
            }

            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let mut coord = make_coordinator(1);
                let acc = coord
                    .start_session(SessionId::const_new::<92>(), wf.clone(), Context::empty(), tag)
                    .ok()?;

                // 1. Valid contexts + conflicting rejected ID fails with SnapshotConflict.
                let conflict_with_ctx = StaticSnapshotStore(EventLogSnapshot {
                    accepted: vec![acc.clone()],
                    rejected: vec![acc.id()],
                });
                let res_conflict = Coordinator::recover(
                    conflict_with_ctx,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                );
                assert_eq!(res_conflict.err(), Some(RuntimeError::SnapshotConflict(acc.id())));

                // 2. Missing context on Fact 0 + structural duplicate SessionStarted on Fact 1
                // preserves structural KernelError precedence over IncompleteContextRecovery.
                let mut env2 = DeterministicEnv::new();
                let _ = crate::env::RuntimeEnv::next_event_id(&mut env2, COORDINATOR_PRODUCER);
                let mut coord2 = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    env2,
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                let dup_acc = coord2
                    .start_session(SessionId::const_new::<92>(), wf, Context::empty(), tag)
                    .ok()?;
                let structural_and_missing = StaticSnapshotStore(EventLogSnapshot {
                    accepted: vec![acc.clone(), dup_acc.clone()],
                    rejected: Vec::new(),
                });
                let res_structural = Coordinator::recover(
                    structural_and_missing,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(
                    res_structural.err(),
                    Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                );

                // 3. Structural error with valid contexts surfaces directly from replay_with_contexts.
                let structural_with_ctx = StaticSnapshotStore(EventLogSnapshot {
                    accepted: vec![acc, dup_acc],
                    rejected: Vec::new(),
                });
                let res_direct = Coordinator::recover(
                    structural_with_ctx,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                );
                assert_eq!(
                    res_direct.err(),
                    Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn snapshot_conflict_precedes_non_monotonic_job_output_during_recovery() {
            use symbiote_context::ContextId;

            struct StaticSnapshotStore(EventLogSnapshot);

            impl EventLogStore for StaticSnapshotStore {
                fn persist_accepted(
                    &mut self,
                    _event: &symbiote_event_log::Accepted<Fact>,
                ) -> Result<(), StoreError> {
                    Ok(())
                }

                fn persist_rejected(
                    &mut self,
                    _event_id: EventId,
                    _reason: &str,
                ) -> Result<(), StoreError> {
                    Ok(())
                }

                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    Ok(self.0.clone())
                }
            }

            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = make_coordinator(1);
                let start = coord
                    .start_session(
                        SessionId::const_new::<94>(),
                        wf,
                        Context::try_new(vec!["a".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["b".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let accepted = coord.view().event_log().accepted().to_vec();
                let bad_contexts = ContextStore::from_entries([
                    (ContextId::const_new::<1>(), Context::try_new(vec!["a".to_owned()]).ok()?),
                    (ContextId::const_new::<2>(), Context::try_new(vec!["bad".to_owned()]).ok()?),
                ])
                .ok()?;

                // SnapshotConflict must take precedence over JobOutputNotMonotonic.
                let both_broken = StaticSnapshotStore(EventLogSnapshot {
                    accepted: accepted.clone(),
                    rejected: vec![start.id()],
                });
                let res_conflict = Coordinator::recover(
                    both_broken,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    bad_contexts.clone(),
                );
                assert_eq!(res_conflict.err(), Some(RuntimeError::SnapshotConflict(start.id())));

                // Without the rejected-ID collision, JobOutputNotMonotonic surfaces cleanly.
                let non_mono_only =
                    StaticSnapshotStore(EventLogSnapshot { accepted, rejected: Vec::new() });
                let res_non_mono = Coordinator::recover(
                    non_mono_only,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    bad_contexts,
                );
                assert_eq!(
                    res_non_mono.err(),
                    Some(RuntimeError::Kernel(KernelError::JobOutputNotMonotonic {
                        job: j1,
                        output_context_id: ContextId::const_new::<2>(),
                    }))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    type DurableCoord = Coordinator<
        String,
        InMemoryEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        DurableMockWorker,
        DeterministicEnv,
    >;

    fn make_running_durable_session(session: SessionId, goal: &str) -> Option<DurableCoord> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(
            coord
                .start_session(session, wf, Context::try_new(vec![goal.to_owned()]).ok()?, tag)
                .ok()?,
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(coord)
    }

    mod verify_worker_binding {
        use super::*;

        #[test]
        fn checks_compatibility_without_consuming_worker() {
            let checked = (|| -> Option<()> {
                let a = make_running_durable_session(SessionId::const_new::<80>(), "goal-A")?;
                let b = make_running_durable_session(SessionId::const_new::<81>(), "goal-B")?;
                let binding_a = a.session_binding()?;
                let binding_b = b.session_binding()?;

                assert_eq!(
                    DurableCoord::verify_worker_binding(a.store(), a.contexts(), a.worker()),
                    Ok(Some(binding_a))
                );
                assert_eq!(
                    DurableCoord::verify_worker_binding(b.store(), b.contexts(), a.worker()),
                    Err(RuntimeError::WorkerSessionMismatch {
                        expected: Some(binding_b),
                        actual: binding_a,
                    })
                );
                assert_eq!(
                    DurableCoord::verify_worker_binding(
                        &InMemoryEventLogStore::new(),
                        &ContextStore::new(),
                        &DurableMockWorker::default(),
                    ),
                    Ok(None)
                );
                assert!(matches!(
                    Coordinator::<
                        String,
                        FailingStore,
                        InMemoryPatternCatalog<CapabilityId, GuardTag>,
                        DurableMockWorker,
                        DeterministicEnv,
                        CausalFifoRanker,
                    >::verify_worker_binding(
                        &FailingStore::new(true, false, false),
                        &ContextStore::new(),
                        &DurableMockWorker::default(),
                    ),
                    Err(RuntimeError::Store(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        enum BindBehavior {
            BindMatching(SessionBinding, Context<String>),
            BindWithoutRecord,
            RejectVerify(WorkerSessionError),
            AlreadyBound(SessionBinding),
            DirtyUnbound,
            MismatchedAfterBind(SessionBinding),
            MismatchedContextAfterBind(SessionBinding, Context<String>),
        }

        struct BindEdgeWorker {
            behavior: BindBehavior,
            bound: Option<SessionBinding>,
            bound_ctx: Option<Context<String>>,
        }

        impl WorkerPort<String> for BindEdgeWorker {
            fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

            fn producer_provenance(
                &self,
                _job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                None
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                None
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
                self.bound
            }

            fn retention_state(&self) -> crate::WorkerRetentionState {
                crate::WorkerRetentionState::Clean
            }

            fn session_initial_context(&self) -> Option<&Context<String>> {
                self.bound_ctx.as_ref()
            }

            fn verify_session_binding(
                &self,
                _expected: SessionBinding,
            ) -> Result<(), WorkerSessionError> {
                Ok(())
            }

            fn verify_session_binding_with_context(
                &self,
                _expected: SessionBinding,
                _initial_context: &Context<String>,
            ) -> Result<(), WorkerSessionError> {
                if let BindBehavior::RejectVerify(err) = self.behavior {
                    return Err(err);
                }
                Ok(())
            }

            fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
                match &self.behavior {
                    BindBehavior::BindMatching(expected, ctx) => {
                        self.bound = Some(*expected);
                        self.bound_ctx = Some(ctx.clone());
                        Ok(())
                    }
                    BindBehavior::BindWithoutRecord => Ok(()),
                    BindBehavior::RejectVerify(err) => Err(*err),
                    BindBehavior::AlreadyBound(other) => {
                        Err(WorkerSessionError::AlreadyBound(*other))
                    }
                    BindBehavior::DirtyUnbound => Err(WorkerSessionError::DirtyUnbound),
                    BindBehavior::MismatchedAfterBind(other) => {
                        self.bound = Some(*other);
                        Ok(())
                    }
                    BindBehavior::MismatchedContextAfterBind(expected, other_ctx) => {
                        self.bound = Some(*expected);
                        self.bound_ctx = Some(other_ctx.clone());
                        Ok(())
                    }
                }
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

            fn deliver_steering_guidance(
                &mut self,
                _job: JobId,
                _guidance: &[crate::SteeringGuidance],
            ) {
            }
        }

        #[test]
        fn verify_or_bind_worker_reports_bind_errors_and_post_bind_mismatch() {
            let expected = SessionBinding::new(
                SessionId::const_new::<82>(),
                SessionOriginDigest::from_bytes(b"expected-bind"),
            );
            let other = SessionBinding::new(
                SessionId::const_new::<83>(),
                SessionOriginDigest::from_bytes(b"other-bind"),
            );

            let empty_ctx = Context::<String>::empty();
            let other_ctx =
                Context::try_new(vec!["other".to_owned()]).unwrap_or_else(|_| Context::empty());
            let mut already = BindEdgeWorker {
                behavior: BindBehavior::AlreadyBound(other),
                bound: None,
                bound_ctx: None,
            };
            assert_eq!(
                crate::coordinator::verify_or_bind_worker(
                    &mut already,
                    Some((expected, &empty_ctx))
                ),
                Err(RuntimeError::WorkerSessionMismatch {
                    expected: Some(expected),
                    actual: other,
                })
            );

            let mut dirty = BindEdgeWorker {
                behavior: BindBehavior::DirtyUnbound,
                bound: None,
                bound_ctx: None,
            };
            assert_eq!(
                crate::coordinator::verify_or_bind_worker(&mut dirty, Some((expected, &empty_ctx))),
                Err(RuntimeError::DirtyUnboundWorker { expected: Some(expected) })
            );

            let mut mismatched = BindEdgeWorker {
                behavior: BindBehavior::MismatchedAfterBind(other),
                bound: None,
                bound_ctx: None,
            };
            assert_eq!(
                crate::coordinator::verify_or_bind_worker(
                    &mut mismatched,
                    Some((expected, &empty_ctx)),
                ),
                Err(RuntimeError::WorkerSessionMismatch {
                    expected: Some(expected),
                    actual: other,
                })
            );

            // Unbound worker carrying an initial context fails pre-start compatibility check.
            let unbound_with_ctx = BindEdgeWorker {
                behavior: BindBehavior::DirtyUnbound,
                bound: None,
                bound_ctx: Some(other_ctx.clone()),
            };
            assert_eq!(
                crate::coordinator::check_worker_binding_compatible(&unbound_with_ctx, None),
                Err(RuntimeError::DirtyUnboundWorker { expected: None })
            );

            // Worker whose post-bind initial context differs from expected fails closed.
            let mut mismatched_ctx = BindEdgeWorker {
                behavior: BindBehavior::MismatchedContextAfterBind(expected, other_ctx),
                bound: None,
                bound_ctx: None,
            };
            assert_eq!(
                crate::coordinator::verify_or_bind_worker(
                    &mut mismatched_ctx,
                    Some((expected, &empty_ctx)),
                ),
                Err(RuntimeError::WorkerSessionMismatch {
                    expected: Some(expected),
                    actual: expected,
                })
            );
        }

        #[test]
        fn verify_or_bind_worker_accepts_clean_and_matching_and_propagates_verify_error() {
            let expected = SessionBinding::new(
                SessionId::const_new::<82>(),
                SessionOriginDigest::from_bytes(b"expected-bind"),
            );
            let empty_ctx = Context::<String>::empty();
            let mut clean_none = BindEdgeWorker {
                behavior: BindBehavior::BindWithoutRecord,
                bound: None,
                bound_ctx: None,
            };
            assert_eq!(crate::coordinator::verify_or_bind_worker(&mut clean_none, None), Ok(()));
            assert_eq!(
                crate::coordinator::verify_or_bind_worker(
                    &mut clean_none,
                    Some((expected, &empty_ctx)),
                ),
                Ok(())
            );
            let mut matching = BindEdgeWorker {
                behavior: BindBehavior::BindMatching(expected, empty_ctx.clone()),
                bound: None,
                bound_ctx: None,
            };
            assert_eq!(
                crate::coordinator::verify_or_bind_worker(
                    &mut matching,
                    Some((expected, &empty_ctx)),
                ),
                Ok(())
            );
            let mut verify_err = BindEdgeWorker {
                behavior: BindBehavior::RejectVerify(WorkerSessionError::DirtyUnbound),
                bound: None,
                bound_ctx: None,
            };
            assert_eq!(
                crate::coordinator::verify_or_bind_worker(
                    &mut verify_err,
                    Some((expected, &empty_ctx)),
                ),
                Err(RuntimeError::DirtyUnboundWorker { expected: Some(expected) })
            );
        }
    }

    mod try_recover {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::*;
        use crate::{AcceptedReportMetadata, ExpansionProposalIdentity, WorkerReportDigest};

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

            fn producer_provenance(
                &self,
                job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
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

            fn verify_session_binding(
                &self,
                expected: SessionBinding,
            ) -> Result<(), WorkerSessionError> {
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

            fn deliver_steering_guidance(
                &mut self,
                job: JobId,
                guidance: &[crate::SteeringGuidance],
            ) {
                self.inner.deliver_steering_guidance(job, guidance);
            }
        }

        #[test]
        fn preserves_foreign_worker_without_dropping_on_binding_mismatch() {
            let checked = (|| -> Option<()> {
                let a = make_running_durable_session(SessionId::const_new::<82>(), "goal-A")?;
                let b = make_running_durable_session(SessionId::const_new::<83>(), "goal-B")?;
                let binding_a = a.session_binding()?;
                let binding_b = b.session_binding()?;

                let drops = Arc::new(AtomicUsize::new(0));
                let spy = DropSpyWorker { inner: a.worker().clone(), drops: Arc::clone(&drops) };

                let res = Coordinator::try_recover(
                    b.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    spy,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    b.contexts().clone(),
                );
                let Err((returned_worker, err)) = res else {
                    return None;
                };
                assert_eq!(drops.load(Ordering::SeqCst), 0);
                assert_eq!(
                    err,
                    RuntimeError::WorkerSessionMismatch {
                        expected: Some(binding_b),
                        actual: binding_a,
                    }
                );
                // Returned worker can still recover its own Session A cleanly.
                let rec_a = Coordinator::try_recover(
                    a.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    returned_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    a.contexts().clone(),
                );
                assert!(rec_a.is_ok());
                assert_eq!(drops.load(Ordering::SeqCst), 0);
                drop(rec_a);
                assert_eq!(drops.load(Ordering::SeqCst), 1);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        fn ref_fnv1a_128(bytes: &[u8]) -> u128 {
            let mut state: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
            for &b in bytes {
                state ^= u128::from(b);
                state = state.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
            }
            state
        }

        #[test]
        fn canonical_digest_encoder_and_feed_match_reference_fnv1a128_bytes() {
            use symbiote_kernel::{FailureKind, RetrySafetyEvidence, RetryWitnessId};

            use crate::CanonicalDigestEncoder;

            let mut enc = CanonicalDigestEncoder::default();
            enc.write_bytes(b"hdr");
            enc.write_u8(0x2a);
            enc.write_u16(0x1234);
            enc.write_u64(0x0102_0304_0506_0708);
            enc.write_len(3);
            enc.write_len_prefixed_bytes(b"ab");
            enc.write_str("xy");

            let mut expected_bytes = Vec::new();
            expected_bytes.extend_from_slice(b"hdr");
            expected_bytes.push(0x2a);
            expected_bytes.extend_from_slice(&0x1234u16.to_le_bytes());
            expected_bytes.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
            expected_bytes.extend_from_slice(&3u64.to_le_bytes());
            expected_bytes.extend_from_slice(&2u64.to_le_bytes());
            expected_bytes.extend_from_slice(b"ab");
            expected_bytes.extend_from_slice(&2u64.to_le_bytes());
            expected_bytes.extend_from_slice(b"xy");
            assert_eq!(enc.finish_u128(), ref_fnv1a_128(&expected_bytes));

            let mut feed_enc = CanonicalDigestEncoder::new();
            feed_enc.write_context_item("alpha");
            feed_enc.write_context_item(&"beta".to_owned());
            feed_enc.write_context_item(b"raw".as_slice());
            feed_enc.write_context_item(&b"vec".to_vec());
            feed_enc.write_context_item(&"ref-str");
            feed_enc.write_context_item(&7u8);
            feed_enc.write_context_item(&513u16);
            feed_enc.write_context_item(&99_001u64);
            feed_enc.write_retry_safety_evidence(RetrySafetyEvidence::typed_semantics(
                RetryWitnessId::const_new::<11>(),
            ));
            feed_enc.write_retry_safety_evidence(RetrySafetyEvidence::explicit_policy(
                RetryWitnessId::const_new::<22>(),
            ));
            for kind in [
                FailureKind::CapabilityError,
                FailureKind::ValidationRejected,
                FailureKind::TimedOut,
                FailureKind::Cancelled,
            ] {
                feed_enc.write_failure_kind(kind);
            }

            let mut feed_bytes = Vec::new();
            feed_bytes.extend_from_slice(&5u64.to_le_bytes());
            feed_bytes.extend_from_slice(b"alpha");
            feed_bytes.extend_from_slice(&4u64.to_le_bytes());
            feed_bytes.extend_from_slice(b"beta");
            feed_bytes.extend_from_slice(&3u64.to_le_bytes());
            feed_bytes.extend_from_slice(b"raw");
            feed_bytes.extend_from_slice(&3u64.to_le_bytes());
            feed_bytes.extend_from_slice(b"vec");
            feed_bytes.extend_from_slice(&7u64.to_le_bytes());
            feed_bytes.extend_from_slice(b"ref-str");
            feed_bytes.push(7u8);
            feed_bytes.extend_from_slice(&513u16.to_le_bytes());
            feed_bytes.extend_from_slice(&99_001u64.to_le_bytes());
            feed_bytes.push(0u8);
            feed_bytes.extend_from_slice(&11u64.to_le_bytes());
            feed_bytes.push(1u8);
            feed_bytes.extend_from_slice(&22u64.to_le_bytes());
            feed_bytes.extend_from_slice(&[0u8, 1u8, 2u8, 3u8]);
            assert_eq!(feed_enc.finish_u128(), ref_fnv1a_128(&feed_bytes));
        }

        fn expected_succeeded_report_prefix() -> Vec<u8> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(b"symbiote:worker-report:v2");
            bytes.push(6u8);
            bytes.extend_from_slice(&7u64.to_le_bytes());
            bytes.extend_from_slice(&2u16.to_le_bytes());
            bytes.extend_from_slice(&2u64.to_le_bytes());
            bytes.extend_from_slice(&0u64.to_le_bytes());
            bytes.extend_from_slice(&6u64.to_le_bytes());
            bytes.extend_from_slice(b"step-a");
            bytes.push(0xff);
            bytes.extend_from_slice(&1u64.to_le_bytes());
            bytes.extend_from_slice(&6u64.to_le_bytes());
            bytes.extend_from_slice(b"step-b");
            bytes.push(0xff);
            bytes
        }

        #[test]
        fn worker_report_digest_matches_checked_in_golden_vectors() {
            use symbiote_atlas::{PatternId, PatternVersion, sequence};
            use symbiote_kernel::{FailureKind, RetrySafetyEvidence, RetryWitnessId};

            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let pat = PatternId::try_new("remediation".to_owned()).ok()?;

                let succeeded_inline = WorkerReport::Succeeded {
                    job: JobId::const_new::<7>(),
                    outcome: GuardTag::const_new::<2>(),
                    context_delta: vec!["step-a".to_owned(), "step-b".to_owned()],
                    expansion: Some(ExpansionProposal::Inline(wf)),
                };
                let succeeded_pat_ref = WorkerReport::Succeeded {
                    job: JobId::const_new::<7>(),
                    outcome: GuardTag::const_new::<2>(),
                    context_delta: vec!["step-a".to_owned(), "step-b".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: pat,
                        version: Some(PatternVersion::const_new::<3>()),
                    }),
                };
                let failed = WorkerReport::<String>::Failed {
                    job: JobId::const_new::<7>(),
                    reason: FailureKind::ValidationRejected,
                };
                let retry_ev = WorkerReport::<String>::RetryEvidence {
                    job: JobId::const_new::<7>(),
                    evidence: RetrySafetyEvidence::explicit_policy(
                        RetryWitnessId::const_new::<42>(),
                    ),
                };

                let mut failed_bytes = b"symbiote:worker-report:v2".to_vec();
                failed_bytes.push(7u8);
                failed_bytes.extend_from_slice(&7u64.to_le_bytes());
                failed_bytes.push(1u8);

                let mut retry_bytes = b"symbiote:worker-report:v2".to_vec();
                retry_bytes.push(3u8);
                retry_bytes.extend_from_slice(&7u64.to_le_bytes());
                retry_bytes.push(1u8);
                retry_bytes.extend_from_slice(&42u64.to_le_bytes());

                let mut pat_bytes = expected_succeeded_report_prefix();
                pat_bytes.push(2u8);
                pat_bytes.extend_from_slice(&11u64.to_le_bytes());
                pat_bytes.extend_from_slice(b"remediation");
                pat_bytes.push(1u8);
                pat_bytes.extend_from_slice(&3u16.to_le_bytes());

                let mut inline_bytes = expected_succeeded_report_prefix();
                inline_bytes.push(1u8);
                inline_bytes.extend_from_slice(&1u16.to_le_bytes());
                inline_bytes.extend_from_slice(&2u16.to_le_bytes());
                inline_bytes.extend_from_slice(&0u64.to_le_bytes());
                inline_bytes.extend_from_slice(&2u64.to_le_bytes());
                inline_bytes.extend_from_slice(&1u16.to_le_bytes());
                inline_bytes.extend_from_slice(&2u16.to_le_bytes());
                inline_bytes.extend_from_slice(&1u64.to_le_bytes());
                inline_bytes.extend_from_slice(&1u16.to_le_bytes());
                inline_bytes.extend_from_slice(&1u64.to_le_bytes());
                inline_bytes.extend_from_slice(&1u16.to_le_bytes());
                inline_bytes.extend_from_slice(&[0u8, 0u8]);
                inline_bytes.extend_from_slice(&1u64.to_le_bytes());
                inline_bytes.extend_from_slice(&2u16.to_le_bytes());
                inline_bytes.push(0u8);
                inline_bytes.extend_from_slice(&1u16.to_le_bytes());

                let d_inline =
                    super::super::super::compute_worker_report_digest(&succeeded_inline).as_u128();
                let d_pat =
                    super::super::super::compute_worker_report_digest(&succeeded_pat_ref).as_u128();
                let d_failed = super::super::super::compute_worker_report_digest(&failed).as_u128();
                let d_retry =
                    super::super::super::compute_worker_report_digest(&retry_ev).as_u128();

                assert_eq!(d_inline, ref_fnv1a_128(&inline_bytes));
                assert_eq!(d_pat, ref_fnv1a_128(&pat_bytes));
                assert_eq!(d_failed, ref_fnv1a_128(&failed_bytes));
                assert_eq!(d_retry, ref_fnv1a_128(&retry_bytes));

                // Checked-in golden digest locks for canonical stability.
                assert_eq!(format!("{d_inline:032x}"), "c20ccd3266d54f956a0f247c9cf17986");
                assert_eq!(format!("{d_pat:032x}"), "00037710d2c3da095e3ed08701990079");
                assert_eq!(format!("{d_failed:032x}"), "61f168cec1b7f8e9e3b990030e5f210b");
                assert_eq!(format!("{d_retry:032x}"), "8d320d2ffb6c5f40bb02c81a95068735");
                assert_ne!(d_inline, d_pat);
                assert_ne!(d_failed, d_retry);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_on_overflowed_rejected_snapshot_and_initial_load_error() {
            struct OverflowSnapshotStore(EventLogSnapshot);

            impl EventLogStore for OverflowSnapshotStore {
                fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                    Ok(self.0.clone())
                }

                fn persist_accepted(
                    &mut self,
                    _event: &symbiote_event_log::Accepted<Fact>,
                ) -> Result<(), StoreError> {
                    Ok(())
                }

                fn persist_rejected(
                    &mut self,
                    _id: EventId,
                    _reason: &str,
                ) -> Result<(), StoreError> {
                    Ok(())
                }
            }

            let checked = (|| -> Option<()> {
                let mut rejected = Vec::with_capacity(symbiote_event_log::DEFAULT_MAX_REJECTED + 1);
                for seq in 1..=(symbiote_event_log::DEFAULT_MAX_REJECTED as u64 + 1) {
                    rejected.push(EventId::try_new(1, seq).ok()?);
                }
                let store =
                    OverflowSnapshotStore(EventLogSnapshot { accepted: Vec::new(), rejected });
                let overflow_err = Coordinator::try_recover(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                )
                .err()
                .map(|(_, err)| err);
                assert_eq!(overflow_err, Some(RuntimeError::EventLogCapacityExceeded));

                let mut failing_coord = Coordinator::new(
                    FailingStore::new(true, false, false),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert!(matches!(
                    failing_coord.request_cancel(JobId::const_new::<1>()),
                    Err(RuntimeError::Store(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn phase_and_fact_helpers_cover_all_job_and_non_job_fact_arms() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let ctx_id = symbiote_context::ContextId::const_new::<1>();
                let ev_id = EventId::try_new(1, 1).ok()?;
                let cases = [
                    (
                        Fact::JobCreated {
                            job: j1,
                            scope: ROOT_SCOPE_ID,
                            revision: symbiote_kernel::RevisionId::const_new::<1>(),
                            transition: TransitionId::const_new::<1>(),
                            input_tokens: Vec::new(),
                            causes: Vec::new(),
                        },
                        JobPhase::Created,
                    ),
                    (
                        Fact::JobSubmitted {
                            job: j1,
                            deadline_epoch_ms: None,
                            producer_descriptor_id: None,
                            consumed_guidance_count: None,
                            causes: Vec::new(),
                        },
                        JobPhase::Submitted,
                    ),
                    (
                        Fact::JobRetried {
                            superseded: j1,
                            replacement: j2,
                            evidence_event: ev_id,
                            causes: Vec::new(),
                        },
                        JobPhase::Retried,
                    ),
                    (Fact::JobRunning { job: j1, causes: Vec::new() }, JobPhase::Running),
                    (Fact::JobInDoubt { job: j1, causes: Vec::new() }, JobPhase::InDoubt),
                    (
                        Fact::CancelAcknowledged { job: j1, causes: Vec::new() },
                        JobPhase::CancelObserved,
                    ),
                    (
                        Fact::JobSucceeded {
                            job: j1,
                            outcome: tag,
                            output_context_id: ctx_id,
                            proposed_expansion: None,
                            causes: Vec::new(),
                        },
                        JobPhase::Succeeded,
                    ),
                    (
                        Fact::JobFailed {
                            job: j1,
                            reason: FailureKind::CapabilityError,
                            causes: Vec::new(),
                        },
                        JobPhase::Failed,
                    ),
                    (Fact::JobCancelled { job: j1, causes: Vec::new() }, JobPhase::Cancelled),
                    (
                        Fact::JobRetried {
                            superseded: j2,
                            replacement: j1,
                            evidence_event: ev_id,
                            causes: Vec::new(),
                        },
                        JobPhase::Created,
                    ),
                ];

                let non_matching = JobId::const_new::<99>();
                for (fact, expected) in &cases {
                    assert_eq!(
                        crate::coordinator::next_phase_for_job_fact(fact, j1),
                        Some(*expected)
                    );
                    assert_eq!(
                        crate::coordinator::next_phase_for_job_fact(fact, non_matching),
                        None
                    );
                }

                let non_phase_fact = Fact::SpliceRejected {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: ev_id,
                    reason: symbiote_kernel::SpliceRejectionReason::RevisionSpaceExhausted,
                    causes: Vec::new(),
                };
                assert_eq!(crate::coordinator::next_phase_for_job_fact(&non_phase_fact, j1), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fact_worker_report_job_classifies_report_and_non_report_facts() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let ctx_id = symbiote_context::ContextId::const_new::<1>();
                let ev_id = EventId::try_new(1, 1).ok()?;
                let non_phase_fact = Fact::SpliceRejected {
                    scope: ROOT_SCOPE_ID,
                    source_result_event: ev_id,
                    reason: symbiote_kernel::SpliceRejectionReason::RevisionSpaceExhausted,
                    causes: Vec::new(),
                };
                assert_eq!(crate::coordinator::fact_worker_report_job(&non_phase_fact), None);
                assert_eq!(
                    crate::coordinator::fact_worker_report_job(&Fact::JobRunning {
                        job: j1,
                        causes: Vec::new(),
                    }),
                    Some(j1)
                );
                let started_fact = Fact::SessionStarted {
                    session: SessionId::const_new::<1>(),
                    workflow: wf,
                    initial_context_id: ctx_id,
                    entry_outcome: tag,
                    run_salt: None,
                    causes: Vec::new(),
                };
                assert_eq!(crate::coordinator::fact_worker_report_job(&started_fact), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn held_retry_evidence_matches_job_evidence_across_earlier_and_current_doubts() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
                let witness_a = RetryWitnessId::const_new::<1>();
                let witness_b = RetryWitnessId::const_new::<2>();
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<90>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                let ev_a = RetrySafetyEvidence::typed_semantics(witness_a);
                let ev_b = RetrySafetyEvidence::explicit_policy(witness_b);
                let check = |c: &Coordinator<
                    String,
                    InMemoryEventLogStore,
                    InMemoryPatternCatalog<CapabilityId, GuardTag>,
                    MockWorker,
                    DeterministicEnv,
                >,
                             job: JobId,
                             evidence: RetrySafetyEvidence| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &c.persisted,
                        &c.catalog,
                        &c.contexts,
                        &c.persisted_report_metadata,
                        &c.persisted_reports,
                        &WorkerReport::RetryEvidence { job, evidence },
                    )
                };
                assert!(!check(&coord, j2, ev_a));
                assert!(coord.mark_in_doubt(j2).is_ok());
                assert!(coord.mark_in_doubt(j3).is_ok());
                assert!(coord.record_retry_evidence(j3, ev_a).is_ok());
                assert!(!check(&coord, j2, ev_a));
                assert!(coord.record_retry_evidence(j2, ev_b).is_ok());
                assert!(!check(&coord, j2, ev_a));
                assert!(check(&coord, j2, ev_b));

                // Reconcile j2 and enter a second doubt: held unsequenced ev_b still counts as
                // already recorded so recovery/swap never re-admits stale evidence into doubt 2.
                coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j2 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(coord.mark_in_doubt(j2).is_ok());
                assert!(check(&coord, j2, ev_b));
                assert!(!check(&coord, j2, ev_a));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn held_repeat_of_earlier_doubt_evidence_is_acknowledged_while_queued_new_evidence_persists()
         {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>());

                let mut coord = Coordinator::new(
                    CountdownFailStore { inner: InMemoryEventLogStore::new(), fail_on_accept: 0 },
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<91>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let _ = coord.worker_mut().in_flight.remove(&j1);
                assert!(coord.mark_in_doubt(j1).is_ok());
                assert!(coord.record_retry_evidence(j1, ev).is_ok());
                coord.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(coord.mark_in_doubt(j1).is_ok());

                // Recover with a retained worker holding the stale unsequenced evidence from doubt 1.
                let mut stale_worker = DurableMockWorker::default();
                let binding = coord.session_binding()?;
                assert!(stale_worker.bind_session(binding).is_ok());
                stale_worker.unacked = Some(WorkerReport::RetryEvidence { job: j1, evidence: ev });

                let before_len = coord.view().event_log().accepted().len();
                let recovered = Coordinator::recover(
                    CountdownFailStore { inner: coord.store().inner.clone(), fail_on_accept: 0 },
                    InMemoryPatternCatalog::new(),
                    stale_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                // Recovery acknowledged the stale held evidence without adding any event.
                assert_eq!(recovered.worker().unacknowledged_report(), None);
                assert_eq!(recovered.view().event_log().accepted().len(), before_len);
                assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

                // A newly polled equal evidence report whose write fails transiently stays held
                // on the worker across `worker_mut()` until the store succeeds.
                let mut live = recovered;
                live.worker_mut()
                    .reports
                    .push_back(WorkerReport::RetryEvidence { job: j1, evidence: ev });
                live.store_mut().fail_on_accept = 1;
                assert!(matches!(live.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(
                    live.worker().unacknowledged_report(),
                    Some(WorkerReport::RetryEvidence { job: j1, evidence: ev })
                );
                let _ = live.worker_mut();
                assert_eq!(live.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(live.worker().unacknowledged_report(), None);
                assert_eq!(live.view().event_log().accepted().len(), before_len + 1);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn repeated_unsequenced_worker_in_doubt_report_is_acknowledged_as_already_recorded() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());

                // Case 1: worker puts job in doubt, coordinator crashes before ack (and even after
                // recording retry evidence in that doubt), then recovers with worker holding InDoubt.
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<92>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let _ = coord.worker_mut().in_flight.remove(&j1);
                assert!(coord.record_retry_evidence(j1, ev).is_ok());

                let binding = coord.session_binding()?;
                let mut held_worker = DurableMockWorker::default();
                assert!(held_worker.bind_session(binding).is_ok());
                held_worker.unacked = Some(WorkerReport::InDoubt { job: j1 });

                let accepted_before = coord.view().event_log().accepted().len();
                let rejected_before = coord.view().event_log().rejected().len();
                let mut recovered = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::new(),
                    held_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert_eq!(recovered.worker().unacknowledged_report(), None);
                assert_eq!(recovered.view().event_log().accepted().len(), accepted_before);
                assert_eq!(recovered.view().event_log().rejected().len(), rejected_before);

                // Reconcile back to Running, then hold InDoubt via worker swap: this is a new doubt.
                recovered.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                recovered.worker_mut().unacked = Some(WorkerReport::InDoubt { job: j1 });
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(recovered.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));

                // Case 2: coordinator itself marks job in doubt -> held worker InDoubt is refused once.
                let mut coord2 = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord2
                        .start_session(SessionId::const_new::<93>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let _ = coord2.worker_mut().in_flight.remove(&j1);
                assert!(coord2.mark_in_doubt(j1).is_ok());

                let mut held_worker2 = DurableMockWorker::default();
                assert!(held_worker2.bind_session(coord2.session_binding()?).is_ok());
                held_worker2.unacked = Some(WorkerReport::InDoubt { job: j1 });
                let mut recovered2 = Coordinator::recover(
                    coord2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    held_worker2,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord2.contexts().clone(),
                )
                .ok()?;
                assert_eq!(
                    recovered2.worker().unacknowledged_report(),
                    Some(WorkerReport::InDoubt { job: j1 })
                );
                assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(recovered2.worker().unacknowledged_report(), None);
                assert_eq!(recovered2.view().event_log().rejected().len(), 1);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn numbered_worker_takeover_after_unnumbered_reports_preserves_report_seq_1() {
            use crate::{JobReportCursor, JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                // Start with an unnumbered worker emitting Started, InDoubt, and Reconciled.
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<94>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                for report in [
                    WorkerReport::Started { job: j1 },
                    WorkerReport::InDoubt { job: j1 },
                    WorkerReport::Reconciled { job: j1 },
                ] {
                    coord.worker_mut().reports.push_back(report);
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                assert!(coord.store().job_report_cursors().is_empty());

                // A newly attached OrderedWorkerPort starts at seq 1; seq 1 must NOT be dropped
                // despite the three prior unnumbered reports.
                let mut numbered = OrderedWorkerPort::new(DurableMockWorker::default());
                assert!(
                    numbered
                        .bind_session_with_context(coord.session_binding()?, &Context::empty())
                        .is_ok()
                );
                numbered.restore_job_seq(j1, JobReportSeq::INITIAL);
                assert!(
                    numbered
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: JobReportSeq::INITIAL,
                            report: WorkerReport::InDoubt { job: j1 },
                        })
                        .is_ok()
                );
                let mut recovered = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::new(),
                    numbered,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    recovered.store().job_report_cursors().get(&j1),
                    Some(&JobReportCursor::Next(JobReportSeq::const_new::<2>()))
                );

                // Emit seq 2 (Reconciled), then recover again: next expected cursor must be 3
                // (not 6), so seq 3 (Succeeded) completes the session cleanly.
                assert!(
                    recovered
                        .worker_mut()
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: JobReportSeq::const_new::<2>(),
                            report: WorkerReport::Reconciled { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    recovered.store().job_report_cursors().get(&j1),
                    Some(&JobReportCursor::Next(JobReportSeq::const_new::<3>()))
                );

                let mut recovered2 = Coordinator::recover(
                    recovered.store().clone(),
                    InMemoryPatternCatalog::new(),
                    recovered.worker().clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    recovered.contexts().clone(),
                )
                .ok()?;
                assert!(
                    recovered2
                        .worker_mut()
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: JobReportSeq::const_new::<3>(),
                            report: WorkerReport::Succeeded {
                                job: j1,
                                outcome: tag,
                                context_delta: Vec::new(),
                                expansion: None,
                            },
                        })
                        .is_ok()
                );
                assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn duplicate_sequenced_report_across_worker_swap_is_dropped_and_watches_unowned_job() {
            use crate::{
                JobReportCursor, JobReportSeq, OrderedWorkerPort, ReportDropCause,
                SequencedWorkerReport,
            };
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let s1 = JobReportSeq::INITIAL;

                // Start session and submit j1, then recover with worker A holding Started(1).
                let mut initial = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    OrderedWorkerPort::new(DurableMockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    initial
                        .start_session(SessionId::const_new::<95>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(initial.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(initial.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let binding = initial.session_binding()?;

                let mut worker_a = OrderedWorkerPort::new(DurableMockWorker::default());
                assert!(worker_a.bind_session_with_context(binding, &Context::empty()).is_ok());
                worker_a.restore_job_seq(j1, s1);
                assert!(
                    worker_a
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s1,
                            report: WorkerReport::Started { job: j1 },
                        })
                        .is_ok()
                );
                // Pull Started(1) into worker_a's unacknowledged slot before recovery.
                assert_eq!(worker_a.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));

                let mut coord = Coordinator::recover(
                    initial.store().clone(),
                    InMemoryPatternCatalog::new(),
                    worker_a,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    initial.contexts().clone(),
                )
                .ok()?;

                // Swap in worker B holding a DIFFERENT report with the same seq 1 (InDoubt(1))
                // and owning nothing else.
                let mut worker_b = OrderedWorkerPort::new(DurableMockWorker::default());
                assert!(worker_b.bind_session_with_context(binding, &Context::empty()).is_ok());
                worker_b.restore_job_seq(j1, s1);
                assert!(
                    worker_b
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s1,
                            report: WorkerReport::InDoubt { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(worker_b.poll_durable_report(), Some(WorkerReport::InDoubt { job: j1 }));
                *coord.worker_mut() = worker_b;

                // Tick 1 accepts Started(1) (which was already queued first).
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
                assert_eq!(
                    coord.store().job_report_cursor(j1),
                    Some(JobReportCursor::Next(JobReportSeq::const_new::<2>()))
                );

                // Tick 2 drops worker B's conflicting InDoubt(1) with ReportDropped(NumberUsed)
                // instead of admitting it.
                let dropped = coord.tick().ok()?;
                assert_eq!(
                    dropped,
                    TickOutcome::ReportDropped {
                        job: j1,
                        cause: ReportDropCause::NumberUsed { seq: s1, other_recorded: true },
                    }
                );
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
                assert_eq!(coord.worker().unacknowledged_report(), None);

                // Tick 3: worker B owns nothing after forgetting InDoubt(1), so watch_forgotten
                // marks the orphaned Running job InDoubt rather than wedging in Blocked.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn recovery_reports_conflicting_held_seq_and_silently_drops_exact_repeat() {
            use crate::{JobReportSeq, OrderedWorkerPort, ReportDropCause, SequencedWorkerReport};
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let s1 = JobReportSeq::INITIAL;

                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    OrderedWorkerPort::new(DurableMockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<97>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(
                    coord
                        .worker_mut()
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s1,
                            report: WorkerReport::Started { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let binding = coord.session_binding()?;

                let mut worker_c = OrderedWorkerPort::new(DurableMockWorker::default());
                assert!(worker_c.bind_session_with_context(binding, &Context::empty()).is_ok());
                worker_c.restore_job_seq(j1, s1);
                assert!(
                    worker_c
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s1,
                            report: WorkerReport::Reconciled { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(
                    worker_c.poll_durable_report(),
                    Some(WorkerReport::Reconciled { job: j1 })
                );
                let mut rec_conflict = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::new(),
                    worker_c,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert_eq!(
                    rec_conflict.mark_in_doubt(j1),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(
                    rec_conflict.tick().ok()?,
                    TickOutcome::ReportDropped {
                        job: j1,
                        cause: ReportDropCause::NumberUsed { seq: s1, other_recorded: true },
                    }
                );

                let mut worker_repeat = OrderedWorkerPort::new(DurableMockWorker::default());
                assert!(
                    worker_repeat.bind_session_with_context(binding, &Context::empty()).is_ok()
                );
                worker_repeat.restore_job_seq(j1, s1);
                assert!(
                    worker_repeat
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s1,
                            report: WorkerReport::Started { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(
                    worker_repeat.poll_durable_report(),
                    Some(WorkerReport::Started { job: j1 })
                );
                let rec_repeat = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::new(),
                    worker_repeat,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec_repeat.worker().unacknowledged_report(), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn dropped_sequenced_report_does_not_hide_overdue_cancel_and_handles_unknown_digest() {
            use crate::{JobReportSeq, OrderedWorkerPort, ReportDropCause, SequencedWorkerReport};
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let s1 = JobReportSeq::INITIAL;

                // Use a minimal store whose persisted seq 1 was a refusal (so no accepted digest
                // exists for seq 1): a queued second report with seq 1 gets other_recorded: false.
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    OrderedWorkerPort::new(DurableMockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<96>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let binding = coord.session_binding()?;

                // Worker A holds a refused Reconciled(1), then worker B holds Started(1) before tick.
                let mut worker_a = OrderedWorkerPort::new(DurableMockWorker::default());
                assert!(worker_a.bind_session_with_context(binding, &Context::empty()).is_ok());
                worker_a.restore_job_seq(j1, s1);
                assert!(
                    worker_a
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s1,
                            report: WorkerReport::Reconciled { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(
                    worker_a.poll_durable_report(),
                    Some(WorkerReport::Reconciled { job: j1 })
                );
                let mut rec = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::new(),
                    worker_a,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;

                let mut worker_b = OrderedWorkerPort::new(DurableMockWorker::default());
                assert!(worker_b.bind_session_with_context(binding, &Context::empty()).is_ok());
                worker_b.restore_job_seq(j1, s1);
                assert!(
                    worker_b
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s1,
                            report: WorkerReport::Started { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(worker_b.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
                *rec.worker_mut() = worker_b;

                // Tick 1 refuses Reconciled(1) and stores cursor Next(2).
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                // Tick 2 drops Started(1) with other_recorded: false (first seq 1 was refused).
                assert_eq!(
                    rec.tick().ok()?,
                    TickOutcome::ReportDropped {
                        job: j1,
                        cause: ReportDropCause::NumberUsed { seq: s1, other_recorded: false },
                    }
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn refused_held_report_on_swapped_worker_marks_unowned_running_job_in_doubt() {
            use crate::{JobReportSeq, OrderedWorkerPort, SequencedWorkerReport};
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let s1 = JobReportSeq::INITIAL;
                let s2 = JobReportSeq::const_new::<2>();

                // Worker A starts j1 in a normal poll (and does not remain in owned_jobs once
                // swapped to a same-session bound worker that runs nothing).
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    OrderedWorkerPort::new(MockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<98>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(
                    coord
                        .worker_mut()
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s1,
                            report: WorkerReport::Started { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
                let binding = coord.session_binding()?;

                // Swap in worker B (already bound to same session, runs nothing) holding a
                // Reconciled(2) report that the kernel will refuse while j1 is Running.
                let mut worker_b = OrderedWorkerPort::new(MockWorker::default());
                assert!(worker_b.bind_session_with_context(binding, &Context::empty()).is_ok());
                worker_b.restore_job_seq(j1, s2);
                assert!(
                    worker_b
                        .enqueue_sequenced_report(SequencedWorkerReport {
                            seq: s2,
                            report: WorkerReport::Reconciled { job: j1 },
                        })
                        .is_ok()
                );
                assert_eq!(
                    worker_b.poll_durable_report(),
                    Some(WorkerReport::Reconciled { job: j1 })
                );
                *coord.worker_mut() = worker_b;

                // Tick 1 refuses Reconciled(2) and retires it from worker B.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.worker().unacknowledged_report(), None);
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

                // Tick 2 detects that nobody owns j1 and marks it InDoubt instead of wedging.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fences_succeeded_canceled_job_and_ignores_non_report_worker_facts_on_restore() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = make_coordinator(1);
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<91>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let cancel_ev = coord.request_cancel(j1).ok()?.id();
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["raced-success".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
                assert_eq!(
                    crate::coordinator::collect_outstanding_cancel_jobs(coord.view()).get(&j1),
                    Some(&cancel_ev)
                );
                assert!(crate::coordinator::collect_retired_jobs(coord.view()).contains(&j1));

                let mut contexts = ContextStore::<String>::new();
                let init_ctx_id = contexts.intern(Context::empty()).ok()?;
                let mut state = symbiote_kernel::ExecutionState::new();
                let start_ev = EventId::try_new(WORKER_PRODUCER.as_u16(), 1).ok()?;
                let proposal = symbiote_event_log::Proposal::new(
                    start_ev,
                    symbiote_kernel::Command::StartSession {
                        session: SessionId::const_new::<92>(),
                        workflow: wf,
                        initial_context_id: init_ctx_id,
                        entry_outcome: tag,
                        run_salt: None,
                    },
                );
                let mut store = InMemoryEventLogStore::new();
                let decision = state
                    .apply_with_contexts_and_persist(proposal, &contexts, |d| match d {
                        Ok(acc) => store.persist_accepted(acc),
                        Err((id, r)) => store.persist_rejected(id, &r.to_string()),
                    })
                    .ok()?;
                assert!(decision.is_ok());
                let recovered = Coordinator::try_recover(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                );
                assert!(recovered.is_ok());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        struct NoMetadataStore(InMemoryEventLogStore);

        impl EventLogStore for NoMetadataStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                self.0.load_snapshot()
            }

            fn persist_accepted(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
            ) -> Result<(), StoreError> {
                self.0.persist_accepted(event)
            }

            fn persist_accepted_with_metadata(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
                _metadata: &crate::AcceptedReportMetadata,
            ) -> Result<(), StoreError> {
                self.0.persist_accepted(event)
            }

            fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
                self.0.persist_rejected(id, reason)
            }

            fn persist_rejected_with_cursor(
                &mut self,
                id: EventId,
                reason: &str,
                cursor: Option<(JobId, crate::JobReportCursor)>,
            ) -> Result<(), StoreError> {
                self.0.persist_rejected_with_cursor(id, reason, cursor)
            }

            fn persist_job_report_cursor(
                &mut self,
                job: JobId,
                cursor: crate::JobReportCursor,
            ) -> Result<(), StoreError> {
                self.0.persist_job_report_cursor(job, cursor)
            }

            fn job_report_cursors(
                &self,
            ) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
                self.0.job_report_cursors()
            }
        }

        #[test]
        fn deduplicates_succeeded_reports_across_metadata_and_fallback_branches() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let other_tag = GuardTag::const_new::<2>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let empty_meta = BTreeMap::new();
                let missing_proposal = ExpansionProposal::PatternRef {
                    id: PatternId::try_new("missing-pattern".to_owned()).ok()?,
                    version: None,
                };

                let mut succ_coord = Coordinator::new(
                    NoMetadataStore(InMemoryEventLogStore::new()),
                    catalog.clone(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    succ_coord
                        .start_session(SessionId::const_new::<93>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                succ_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let succ_report = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
                    expansion: None,
                };
                succ_coord.worker_mut().reports.push_back(succ_report.clone());
                assert_eq!(succ_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let empty_reports = BTreeMap::new();
                let check_dup = |ctxs: &ContextStore<String>,
                                 meta: &BTreeMap<_, _>,
                                 report: &WorkerReport<String>| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &succ_coord.persisted,
                        &catalog,
                        ctxs,
                        meta,
                        &empty_reports,
                        report,
                    )
                };
                let ok_delta = vec!["ok".to_owned()];
                let succ = |job, outcome, delta, expansion| WorkerReport::Succeeded {
                    job,
                    outcome,
                    context_delta: delta,
                    expansion,
                };
                assert!(!check_dup(
                    succ_coord.contexts(),
                    &empty_meta,
                    &succ(j2, tag, ok_delta.clone(), None),
                ));
                assert!(!check_dup(
                    succ_coord.contexts(),
                    &empty_meta,
                    &succ(j1, other_tag, ok_delta.clone(), None),
                ));
                assert!(check_dup(
                    succ_coord.contexts(),
                    &succ_coord.persisted_report_metadata,
                    &succ_report,
                ));
                assert!(!check_dup(
                    succ_coord.contexts(),
                    &succ_coord.persisted_report_metadata,
                    &succ(j1, tag, vec!["different".to_owned()], None),
                ));
                assert!(!check_dup(
                    succ_coord.contexts(),
                    &empty_meta,
                    &succ(j1, tag, ok_delta, Some(missing_proposal)),
                ));
                assert!(!check_dup(&ContextStore::<String>::new(), &empty_meta, &succ_report));
                assert!(!check_dup(
                    succ_coord.contexts(),
                    &empty_meta,
                    &succ(j1, tag, vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1], None),
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn deduplicates_validation_rejected_and_failed_reports_across_metadata_branches() {
            let checked = (|| -> Option<()> {
                let (wf, tag, other_tag, j1, j2) = (
                    sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                    GuardTag::const_new::<1>(),
                    GuardTag::const_new::<2>(),
                    JobId::const_new::<1>(),
                    JobId::const_new::<2>(),
                );
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
                let missing_proposal = ExpansionProposal::PatternRef {
                    id: PatternId::try_new("missing-pattern".to_owned()).ok()?,
                    version: None,
                };
                let mut val_coord = Coordinator::new(
                    NoMetadataStore(InMemoryEventLogStore::new()),
                    catalog.clone(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    val_coord
                        .start_session(SessionId::const_new::<94>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(val_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                val_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(val_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let succ = |job, outcome, context_delta, expansion| WorkerReport::Succeeded {
                    job,
                    outcome,
                    context_delta,
                    expansion,
                };
                let missing_exp_report = succ(j1, tag, Vec::new(), Some(missing_proposal.clone()));
                val_coord.worker_mut().reports.push_back(missing_exp_report.clone());
                assert_eq!(val_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let check_dup = |ctxs: &ContextStore<String>,
                                 meta: &BTreeMap<_, _>,
                                 reports: &BTreeMap<_, _>,
                                 report: &WorkerReport<String>| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &val_coord.persisted,
                        &catalog,
                        ctxs,
                        meta,
                        reports,
                        report,
                    )
                };
                let (ctxs, mem, exact) = (
                    val_coord.contexts(),
                    &val_coord.persisted_report_metadata,
                    &val_coord.persisted_reports,
                );
                let check_empty =
                    |r: &WorkerReport<String>| check_dup(ctxs, &empty_meta, &empty_reports, r);
                let failed = |job, reason| WorkerReport::Failed { job, reason };
                for neg in [
                    succ(j2, tag, Vec::new(), None),
                    missing_exp_report.clone(),
                    succ(j1, tag, vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1], None),
                    succ(j1, tag, vec!["small".to_owned()], None),
                    failed(j1, FailureKind::ValidationRejected),
                    failed(j2, FailureKind::ValidationRejected),
                    failed(j1, FailureKind::CapabilityError),
                    WorkerReport::RetryEvidence {
                        job: j1,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::const_new::<3>(),
                        ),
                    },
                ] {
                    assert!(!check_empty(&neg));
                }
                for neg_mem in [
                    succ(j1, other_tag, Vec::new(), None),
                    succ(j1, other_tag, Vec::new(), Some(missing_proposal.clone())),
                    succ(j1, tag, vec!["other".to_owned()], Some(missing_proposal)),
                    missing_exp_report.clone(),
                ] {
                    assert!(!check_dup(ctxs, mem, &empty_reports, &neg_mem));
                }
                assert!(check_dup(ctxs, mem, exact, &missing_exp_report));
                assert!(!check_dup(ctxs, mem, exact, &failed(j1, FailureKind::ValidationRejected)));
                assert!(!check_dup(
                    &ContextStore::<String>::new(),
                    &empty_meta,
                    &empty_reports,
                    &succ(j1, tag, Vec::new(), None),
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn deduplicates_cancelled_and_cancel_acknowledged_and_non_running_validation_failures() {
            let checked = (|| -> Option<()> {
                let (wf, tag, j1, j2) = (
                    sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                    GuardTag::const_new::<1>(),
                    JobId::const_new::<1>(),
                    JobId::const_new::<2>(),
                );
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
                let mut cancel_coord = make_coordinator(1);
                drop(
                    cancel_coord
                        .start_session(
                            SessionId::const_new::<95>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                cancel_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let cancel_acc = cancel_coord.request_cancel(j1).ok()?;
                let wrong_event = EventId::try_new(9, 99).ok()?;
                cancel_coord.worker_mut().reports.extend([
                    WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_acc.id() },
                    WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled },
                ]);
                for _ in 0..2 {
                    assert_eq!(cancel_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }

                let check_cancel = |report: &WorkerReport<String>| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &cancel_coord.persisted,
                        &catalog,
                        cancel_coord.contexts(),
                        &empty_meta,
                        &empty_reports,
                        report,
                    )
                };
                for (report, expected) in [
                    (
                        WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_acc.id() },
                        true,
                    ),
                    (
                        WorkerReport::CancelAcknowledged { job: j1, cancel_event: wrong_event },
                        false,
                    ),
                    (
                        WorkerReport::CancelAcknowledged { job: j2, cancel_event: cancel_acc.id() },
                        false,
                    ),
                    (WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled }, true),
                    (WorkerReport::Failed { job: j2, reason: FailureKind::Cancelled }, false),
                ] {
                    assert_eq!(check_cancel(&report), expected);
                }
                let cancel_ev_id = cancel_coord.store().accepted().last()?.id();
                let cancel_report =
                    WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled };
                let check_mem = |reports: &BTreeMap<_, _>| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &cancel_coord.persisted,
                        &catalog,
                        cancel_coord.contexts(),
                        &empty_meta,
                        reports,
                        &cancel_report,
                    )
                };
                assert!(check_mem(&cancel_coord.persisted_reports));
                assert!(!check_mem(&BTreeMap::from([(
                    cancel_ev_id,
                    WorkerReport::Started { job: j1 },
                )])));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn deduplicates_succeeded_reports_against_in_memory_exact_reports() {
            let checked = (|| -> Option<()> {
                let (wf, tag, j1) = (
                    sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                    GuardTag::const_new::<1>(),
                    JobId::const_new::<1>(),
                );
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let empty_meta = BTreeMap::new();
                let mut plain = make_coordinator(1);
                drop(
                    plain
                        .start_session(SessionId::const_new::<101>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(plain.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let ok_a = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["a".to_owned()],
                    expansion: None,
                };
                let ok_b = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["b".to_owned()],
                    expansion: None,
                };
                plain
                    .worker_mut()
                    .reports
                    .extend([WorkerReport::Started { job: j1 }, ok_a.clone()]);
                for _ in 0..2 {
                    assert_eq!(plain.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let check = |r: &WorkerReport<String>| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &plain.persisted,
                        &catalog,
                        plain.contexts(),
                        &empty_meta,
                        &plain.persisted_reports,
                        r,
                    )
                };
                assert!(check(&ok_a));
                assert!(!check(&ok_b));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn deduplicates_succeeded_inline_expansion_reports_across_metadata_branches() {
            let checked = (|| -> Option<()> {
                let (wf, wf_a, wf_b, tag, j1) = (
                    sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                    sequence(vec![CapabilityId::const_new::<2>()]).ok()?,
                    sequence(vec![CapabilityId::const_new::<3>()]).ok()?,
                    GuardTag::const_new::<1>(),
                    JobId::const_new::<1>(),
                );
                let pid_a = PatternId::try_new("pat-a".to_owned()).ok()?;
                let v1 = PatternVersion::const_new::<1>();
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
                let mut inline_c = Coordinator::new(
                    NoMetadataStore(InMemoryEventLogStore::new()),
                    catalog.clone(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    inline_c
                        .start_session(SessionId::const_new::<102>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(inline_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let inline_a = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::Inline(wf_a)),
                };
                let inline_b = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::Inline(wf_b)),
                };
                inline_c
                    .worker_mut()
                    .reports
                    .extend([WorkerReport::Started { job: j1 }, inline_a.clone()]);
                for _ in 0..2 {
                    assert_eq!(inline_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let inline_ev_id = inline_c.store().0.accepted().last()?.id();
                let resolved_meta = BTreeMap::from([(
                    inline_ev_id,
                    AcceptedReportMetadata {
                        resolved_pattern: Some((pid_a, v1)),
                        ..AcceptedReportMetadata::default()
                    },
                )]);
                let check = |meta: &BTreeMap<_, _>, r: &WorkerReport<String>| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &inline_c.persisted,
                        &catalog,
                        inline_c.contexts(),
                        meta,
                        &empty_reports,
                        r,
                    )
                };
                assert!(check(&inline_c.persisted_report_metadata, &inline_a));
                assert!(!check(&empty_meta, &inline_b));
                assert!(!check(&resolved_meta, &inline_a));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn deduplicates_succeeded_pattern_ref_reports_across_legacy_and_pinned_branches() {
            let checked = (|| -> Option<()> {
                let (wf, wf_a, tag, j1) = (
                    sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                    sequence(vec![CapabilityId::const_new::<2>()]).ok()?,
                    GuardTag::const_new::<1>(),
                    JobId::const_new::<1>(),
                );
                let (pid_a, pid_b, pid_missing) = (
                    PatternId::try_new("pat-a".to_owned()).ok()?,
                    PatternId::try_new("pat-b".to_owned()).ok()?,
                    PatternId::try_new("pat-missing".to_owned()).ok()?,
                );
                let (v1, v2) = (PatternVersion::const_new::<1>(), PatternVersion::const_new::<2>());
                let mut catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                catalog.register(Pattern::new(pid_a.clone(), v1, wf_a.clone())).ok()?;
                catalog.register(Pattern::new(pid_b.clone(), v1, wf_a)).ok()?;
                let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());

                let mut pat_c = Coordinator::new(
                    NoMetadataStore(InMemoryEventLogStore::new()),
                    catalog.clone(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    pat_c
                        .start_session(SessionId::const_new::<103>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(pat_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let pat_report = |id, version| WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::PatternRef { id, version }),
                };
                let pat_a_v1 = pat_report(pid_a.clone(), Some(v1));
                let pat_a_v2 = pat_report(pid_a.clone(), Some(v2));
                let pat_b_latest = pat_report(pid_b, None);
                let pat_missing = pat_report(pid_missing, None);
                pat_c
                    .worker_mut()
                    .reports
                    .extend([WorkerReport::Started { job: j1 }, pat_a_v1.clone()]);
                for _ in 0..2 {
                    assert_eq!(pat_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let pat_ev_id = pat_c.store().0.accepted().last()?.id();
                let pinned_only_meta = BTreeMap::from([(
                    pat_ev_id,
                    AcceptedReportMetadata {
                        resolved_pattern: Some((pid_a, v1)),
                        ..AcceptedReportMetadata::default()
                    },
                )]);
                let check = |meta: &BTreeMap<_, _>, r: &WorkerReport<String>| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &pat_c.persisted,
                        &catalog,
                        pat_c.contexts(),
                        meta,
                        &empty_reports,
                        r,
                    )
                };
                // Legacy metadata-free path falls back to proposal.resolve(catalog).
                assert!(check(&empty_meta, &pat_a_v1));
                assert!(!check(&empty_meta, &pat_missing));
                // Pinned resolved_pattern path checks exact id and pinned version.
                assert!(check(&pinned_only_meta, &pat_a_v1));
                assert!(!check(&pinned_only_meta, &pat_a_v2));
                assert!(!check(&pinned_only_meta, &pat_b_latest));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn deduplicates_direct_validation_rejected_failures_across_metadata_branches() {
            let checked = (|| -> Option<()> {
                let (wf, tag, j1) = (
                    sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                    GuardTag::const_new::<1>(),
                    JobId::const_new::<1>(),
                );
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
                let mut val_c = Coordinator::new(
                    NoMetadataStore(InMemoryEventLogStore::new()),
                    catalog.clone(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    val_c
                        .start_session(SessionId::const_new::<104>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(val_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let val_report =
                    WorkerReport::Failed { job: j1, reason: FailureKind::ValidationRejected };
                val_c
                    .worker_mut()
                    .reports
                    .extend([WorkerReport::Started { job: j1 }, val_report.clone()]);
                for _ in 0..2 {
                    assert_eq!(val_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let val_ev_id = val_c.store().0.accepted().last()?.id();
                let val_digest = val_c.persisted_report_metadata.get(&val_ev_id)?.report_digest?;
                let wrong_digest = WorkerReportDigest::from_u128(0xdead_beef);
                let check = |meta: &BTreeMap<_, _>, reports: &BTreeMap<_, _>| {
                    crate::coordinator::is_unacknowledged_report_already_persisted(
                        &val_c.persisted,
                        &catalog,
                        val_c.contexts(),
                        meta,
                        reports,
                        &val_report,
                    )
                };
                assert!(check(&empty_meta, &val_c.persisted_reports));
                assert!(check(&val_c.persisted_report_metadata, &empty_reports));
                for bad_meta in [
                    AcceptedReportMetadata {
                        report_digest: Some(wrong_digest),
                        ..AcceptedReportMetadata::default()
                    },
                    AcceptedReportMetadata {
                        succeeded_outcome: Some(tag),
                        report_digest: Some(val_digest),
                        ..AcceptedReportMetadata::default()
                    },
                    AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        succeeded_outcome: Some(tag),
                        report_digest: Some(val_digest),
                        ..AcceptedReportMetadata::default()
                    },
                ] {
                    assert!(!check(&BTreeMap::from([(val_ev_id, bad_meta)]), &empty_reports));
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn deduplicates_timed_out_failures_across_reason_in_memory_and_metadata_branches() {
            let checked = (|| -> Option<()> {
                let (wf, tag, j1) = (
                    sequence(vec![CapabilityId::const_new::<1>()]).ok()?,
                    GuardTag::const_new::<1>(),
                    JobId::const_new::<1>(),
                );
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
                let wrong_digest = WorkerReportDigest::from_u128(0xdead_beef);
                let mut fail_c = Coordinator::new(
                    NoMetadataStore(InMemoryEventLogStore::new()),
                    catalog.clone(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    fail_c
                        .start_session(SessionId::const_new::<105>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(fail_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let timeout_report =
                    WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut };
                let cap_err_report =
                    WorkerReport::Failed { job: j1, reason: FailureKind::CapabilityError };
                fail_c
                    .worker_mut()
                    .reports
                    .extend([WorkerReport::Started { job: j1 }, timeout_report.clone()]);
                for _ in 0..2 {
                    assert_eq!(fail_c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let fail_ev_id = fail_c.store().0.accepted().last()?.id();
                let forged_fail = BTreeMap::from([(fail_ev_id, WorkerReport::Started { job: j1 })]);
                let check =
                    |meta: &BTreeMap<_, _>, reports: &BTreeMap<_, _>, r: &WorkerReport<String>| {
                        crate::coordinator::is_unacknowledged_report_already_persisted(
                            &fail_c.persisted,
                            &catalog,
                            fail_c.contexts(),
                            meta,
                            reports,
                            r,
                        )
                    };
                assert!(!check(&empty_meta, &empty_reports, &cap_err_report));
                assert!(!check(
                    &empty_meta,
                    &empty_reports,
                    &WorkerReport::Failed {
                        job: JobId::const_new::<2>(),
                        reason: FailureKind::TimedOut,
                    },
                ));
                assert!(check(&empty_meta, &fail_c.persisted_reports, &timeout_report));
                assert!(!check(&empty_meta, &forged_fail, &timeout_report));
                for bad_meta in [
                    AcceptedReportMetadata {
                        expansion_identity: Some(ExpansionProposalIdentity::None),
                        ..AcceptedReportMetadata::default()
                    },
                    AcceptedReportMetadata {
                        succeeded_outcome: Some(tag),
                        ..AcceptedReportMetadata::default()
                    },
                    AcceptedReportMetadata {
                        report_digest: Some(wrong_digest),
                        ..AcceptedReportMetadata::default()
                    },
                ] {
                    assert!(!check(
                        &BTreeMap::from([(fail_ev_id, bad_meta)]),
                        &empty_reports,
                        &timeout_report
                    ));
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn ignores_succeeded_against_non_running_validation_rejected_failure() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let (empty_meta, empty_reports) = (BTreeMap::new(), BTreeMap::new());
                let mut sub_fail = make_coordinator(1);
                drop(
                    sub_fail
                        .start_session(SessionId::const_new::<96>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(sub_fail.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                sub_fail.worker_mut().reports.push_back(WorkerReport::Failed {
                    job: j1,
                    reason: FailureKind::ValidationRejected,
                });
                assert_eq!(sub_fail.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let ok_report = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                };
                assert!(!crate::coordinator::is_unacknowledged_report_already_persisted(
                    &sub_fail.persisted,
                    &catalog,
                    sub_fail.contexts(),
                    &empty_meta,
                    &empty_reports,
                    &ok_report,
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn cancel_ack_with_token_ignores_cancel_acknowledged_from_sibling_job() {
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<111>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let j3 = JobId::const_new::<3>();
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
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j3 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let cancel_j2 = coord.request_cancel(j2).ok()?;
                let cancel_j3 = coord.request_cancel(j3).ok()?;
                coord.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged {
                    job: j2,
                    cancel_event: cancel_j2.id(),
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
                let empty_meta = BTreeMap::new();
                let empty_reports = BTreeMap::new();
                assert!(!crate::coordinator::is_unacknowledged_report_already_persisted(
                    &coord.persisted,
                    &catalog,
                    coord.contexts(),
                    &empty_meta,
                    &empty_reports,
                    &WorkerReport::CancelAcknowledged { job: j3, cancel_event: cancel_j3.id() },
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn sequenced_cursor_authority_deduplicates_validation_rejected_and_refuses_duplicate_seq2()
        {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let s1 = crate::JobReportSeq::const_new::<1>();
                let s2 = crate::JobReportSeq::const_new::<2>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

                // 1. Sequenced worker persists Started(seq=1), then crash-recovers with duplicate
                //    Started(seq=2): durable cursor is Next(2), so seq=2 MUST NOT auto-ack!
                let mut c1 = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    crate::OrderedWorkerPort::new(DurableMockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    c1.start_session(
                        SessionId::const_new::<112>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    c1.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: s1,
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c1.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

                let mut w_dup_seq2 = crate::OrderedWorkerPort::new(DurableMockWorker::default());
                w_dup_seq2
                    .bind_session_with_context(c1.session_binding()?, &Context::empty())
                    .ok()?;
                w_dup_seq2.restore_job_cursor(j1, crate::JobReportCursor::Next(s2));
                assert_eq!(
                    w_dup_seq2.enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: s2,
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(
                    w_dup_seq2.poll_durable_report(),
                    Some(WorkerReport::Started { job: j1 })
                );
                let mut rec_dup = Coordinator::try_recover(
                    c1.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w_dup_seq2,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c1.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec_dup.worker().unacknowledged_report_seq(), Some(s2));
                assert_eq!(rec_dup.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                // 2. Sequenced worker persists ValidationRejected Succeeded(seq=2) and crashes
                //    before ack: fresh recovery auto-acks via durable cursor authority (zero refusals).
                let missing_succ = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["bad".to_owned()],
                    expansion: Some(ExpansionProposal::PatternRef {
                        id: PatternId::try_new("missing/seq".to_owned()).ok()?,
                        version: None,
                    }),
                };
                assert_eq!(
                    c1.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: s2,
                        report: missing_succ.clone(),
                    }),
                    Ok(())
                );
                let mut w_before_ack = c1.worker().clone();
                assert_eq!(w_before_ack.poll_durable_report(), Some(missing_succ));
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c1.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

                let mut rec_val = Coordinator::try_recover(
                    c1.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w_before_ack,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c1.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec_val.worker().unacknowledged_report(), None);
                assert_eq!(rec_val.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                assert_eq!(rec_val.store().rejected_reasons(), &[]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn job_report_seq_max_persists_exhausted_cursor_across_fresh_recovery() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    crate::OrderedWorkerPort::new(DurableMockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<113>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord
                    .worker_mut()
                    .restore_job_cursor(j1, crate::JobReportCursor::Next(crate::JobReportSeq::MAX));
                assert_eq!(
                    coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::MAX,
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                let mut w_before_ack = coord.worker().clone();
                assert_eq!(
                    w_before_ack.poll_durable_report(),
                    Some(WorkerReport::Started { job: j1 })
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.store().job_report_cursors().get(&j1),
                    Some(&crate::JobReportCursor::Exhausted)
                );

                // Fresh recovery restores Exhausted cursor, retires unacked MAX report, and rejects further enqueues.
                let mut rec = Coordinator::try_recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w_before_ack,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec.worker().unacknowledged_report(), None);
                assert_eq!(
                    rec.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::MAX,
                        report: WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
                    }),
                    Err(crate::ReportOrderError::SequenceExhausted { job: j1 })
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod try_recover_with_context_sink {
        use super::*;

        #[derive(Debug, Clone, PartialEq, Eq)]
        struct CollidingItem(u32);

        impl core::hash::Hash for CollidingItem {
            fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                state.write_u8(0);
            }
        }

        impl symbiote_context::ContextItemBytes for CollidingItem {
            fn context_item_bytes(&self) -> usize {
                4
            }

            fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                sink(&[0u8]);
            }
        }

        #[derive(Default, Clone)]
        struct CollidingDurableWorker {
            reports: VecDeque<WorkerReport<CollidingItem>>,
            unacked: Option<WorkerReport<CollidingItem>>,
            session: crate::WorkerSessionContextSlot<CollidingItem>,
        }

        impl WorkerPort<CollidingItem> for CollidingDurableWorker {
            fn dispatch(&mut self, _job: DispatchedJob<CollidingItem>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

            fn producer_provenance(
                &self,
                _job: &DispatchedJob<CollidingItem>,
            ) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<CollidingItem>> {
                if let Some(rep) = self.unacked.take() {
                    return Some(rep);
                }
                self.reports.pop_front()
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<CollidingItem>> {
                if let Some(rep) = self.unacked.as_ref() {
                    return Some(rep.clone());
                }
                let next = self.reports.pop_front()?;
                self.unacked = Some(next.clone());
                Some(next)
            }

            fn poll_sequenced_report(
                &mut self,
            ) -> Option<crate::SequencedWorkerReport<CollidingItem>> {
                None
            }

            fn acknowledge_report(&mut self, job: JobId) {
                if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                    self.unacked = None;
                }
            }

            fn unacknowledged_report(&self) -> Option<WorkerReport<CollidingItem>> {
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
            ) -> Result<(), crate::domain::WorkerSessionError> {
                crate::verify_worker_session_binding(
                    self.session_binding(),
                    self.retention_state(),
                    expected,
                )
            }

            fn session_initial_context(&self) -> Option<&Context<CollidingItem>> {
                self.session.initial_context()
            }

            fn verify_session_binding_with_context(
                &self,
                expected: SessionBinding,
                initial_context: &Context<CollidingItem>,
            ) -> Result<(), crate::domain::WorkerSessionError> {
                self.session.verify_with_state(expected, initial_context, self.retention_state())
            }

            fn bind_session_with_context(
                &mut self,
                binding: SessionBinding,
                initial_context: &Context<CollidingItem>,
            ) -> Result<(), crate::domain::WorkerSessionError> {
                self.session.bind_or_verify_with_state(
                    binding,
                    initial_context,
                    self.retention_state(),
                )
            }

            fn bind_session(
                &mut self,
                binding: SessionBinding,
            ) -> Result<(), crate::domain::WorkerSessionError> {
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

        type CollidingCoordinator = Coordinator<
            CollidingItem,
            InMemoryEventLogStore,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            CollidingDurableWorker,
            DeterministicEnv,
        >;

        fn start_colliding_running_session(
            sid: SessionId,
            seed: u32,
        ) -> Option<CollidingCoordinator> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                CollidingDurableWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<CollidingItem>::new(),
            );
            drop(
                coord
                    .start_session(sid, wf, Context::try_new(vec![CollidingItem(seed)]).ok()?, tag)
                    .ok()?,
            );
            for _ in 0..2 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            Some(coord)
        }

        #[test]
        fn rejects_hash_colliding_initial_context_worker_transfer_between_sessions() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let sid = SessionId::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                let session_a = start_colliding_running_session(sid, 1)?;
                let mut session_b = start_colliding_running_session(sid, 2)?;
                let binding = session_a.session_binding()?;
                assert_eq!(session_b.session_binding(), Some(binding));

                let mut foreign_worker = session_a.worker().clone();
                foreign_worker.unacked = Some(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec![CollidingItem(99)],
                    expansion: None,
                });
                let expected_err = RuntimeError::WorkerSessionMismatch {
                    expected: Some(binding),
                    actual: binding,
                };

                assert_eq!(
                    Coordinator::<
                        _,
                        _,
                        InMemoryPatternCatalog<CapabilityId, GuardTag>,
                        _,
                        DeterministicEnv,
                    >::verify_worker_binding(
                        session_b.store(),
                        session_b.contexts(),
                        &foreign_worker,
                    ),
                    Err(expected_err.clone())
                );

                let err = Coordinator::try_recover_with_context_sink(
                    session_b.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    foreign_worker.clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    session_b.contexts().clone(),
                    crate::event_store::NoopContextSink,
                )
                .err()?;
                assert_eq!(err.1, expected_err);
                assert!(err.0.unacknowledged_report().is_some());

                *session_b.worker_mut() = foreign_worker.clone();
                assert_eq!(session_b.tick(), Err(expected_err));
                assert!(session_b.worker().unacknowledged_report().is_some());

                let mut rec_a = Coordinator::try_recover_with_context_sink(
                    session_a.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    foreign_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    session_a.contexts().clone(),
                    crate::event_store::NoopContextSink,
                )
                .ok()?;
                assert_eq!(rec_a.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec_a.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn reopened_file_store_distinguishes_identical_workflow_pattern_refs_and_inline() {
            use symbiote_atlas::{Pattern, PatternId, PatternVersion};

            let checked = (|| -> Option<()> {
                let (j1, tag) = (JobId::const_new::<1>(), GuardTag::const_new::<1>());
                let mut catalog = InMemoryPatternCatalog::new();
                let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
                let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
                let shared = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
                let v1 = PatternVersion::const_new::<1>();
                catalog.register(Pattern::new(pid_a.clone(), v1, shared.clone())).ok()?;
                catalog.register(Pattern::new(pid_b.clone(), v1, shared.clone())).ok()?;

                let dir = std::env::temp_dir()
                    .join(format!("symbiote-pass46-file-expansion-id-{}", std::process::id()));
                drop(std::fs::remove_dir_all(&dir));
                let persistence = crate::SessionPersistence::open(&dir).ok()?;
                let policy = || SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);
                let (ev_store, ctx_log, ctx_store) = persistence.open_session_logs().ok()?;
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut coord = Coordinator::with_context_sink(
                    ev_store,
                    catalog.clone(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    policy(),
                    ctx_store,
                    ctx_log,
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<168>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let succ = |exp| WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["ok".to_owned()],
                    expansion: Some(exp),
                };
                let succ_a = succ(ExpansionProposal::PatternRef { id: pid_a, version: None });
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(succ_a.clone());
                for _ in 0..2 {
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let base_worker = coord.worker().clone();
                drop(coord);

                for mismatch in [
                    succ(ExpansionProposal::PatternRef { id: pid_b, version: None }),
                    succ(ExpansionProposal::Inline(shared)),
                ] {
                    let (s, cl, cs) = persistence.open_session_logs().ok()?;
                    let mut w = base_worker.clone();
                    w.unacked = Some(mismatch);
                    let mut rec = Coordinator::try_recover_with_context_sink(
                        s,
                        catalog.clone(),
                        w,
                        DeterministicEnv::new(),
                        policy(),
                        cs,
                        cl,
                    )
                    .ok()?;
                    assert!(rec.worker().unacknowledged_report().is_some());
                    assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                }

                let (s, cl, cs) = persistence.open_session_logs().ok()?;
                let mut w_same = base_worker;
                w_same.unacked = Some(succ_a);
                let rec_same = Coordinator::try_recover_with_context_sink(
                    s,
                    catalog,
                    w_same,
                    DeterministicEnv::new(),
                    policy(),
                    cs,
                    cl,
                )
                .ok()?;
                assert_eq!(rec_same.worker().unacknowledged_report(), None);
                drop(rec_same);
                drop(std::fs::remove_dir_all(&dir));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_hash_colliding_context_delta_even_when_report_digest_matches() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let rep_one = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec![CollidingItem(1)],
                    expansion: None,
                };
                let rep_two = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec![CollidingItem(2)],
                    expansion: None,
                };
                // Confirm exact hash collision on the 128-bit digest.
                assert_eq!(
                    super::super::super::compute_worker_report_digest(&rep_one),
                    super::super::super::compute_worker_report_digest(&rep_two)
                );

                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    CollidingDurableWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<CollidingItem>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<145>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(rep_one.clone());
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Distinct hash-colliding payload [CollidingItem(2)] MUST NOT be auto-acknowledged.
                let mut w_colliding = coord.worker().clone();
                w_colliding.unacked = Some(rep_two);
                let mut rec_colliding = Coordinator::try_recover_with_context_sink(
                    coord.store().clone(),
                    InMemoryPatternCatalog::new(),
                    w_colliding,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::NoopContextSink,
                )
                .ok()?;
                assert!(rec_colliding.worker().unacknowledged_report().is_some());
                assert_eq!(rec_colliding.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                // Exact equal payload [CollidingItem(1)] IS acknowledged cleanly on recovery.
                let mut w_exact = coord.worker().clone();
                w_exact.unacked = Some(rep_one);
                let rec_exact = Coordinator::try_recover_with_context_sink(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    w_exact,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::NoopContextSink,
                )
                .ok()?;
                assert_eq!(rec_exact.worker().unacknowledged_report(), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fences_superseded_retried_job_on_recovery() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let evidence =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<55>());
                let mut coord = make_coordinator(1);
                drop(
                    coord
                        .start_session(SessionId::const_new::<144>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                drop(coord.mark_in_doubt(j1).ok()?);
                let ev = coord.record_retry_evidence(j1, evidence).ok()?;
                drop(coord.retry_job(j1, ev.id()).ok()?);
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Retried));

                let recovered = Coordinator::try_recover_with_context_sink(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::NoopContextSink,
                )
                .ok()?;
                assert_eq!(recovered.worker().cancelled, vec![j1]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fences_failed_after_cancel_observed_on_recovery_and_worker_swap() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = make_coordinator(1);
                drop(
                    coord
                        .start_session(SessionId::const_new::<143>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let cancel_event = coord.request_cancel(j1).ok()?.id();
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord
                    .worker_mut()
                    .reports
                    .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

                let recovered = Coordinator::try_recover_with_context_sink(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::NoopContextSink,
                )
                .ok()?;
                assert_eq!(recovered.worker().cancelled, vec![j1]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn captures_unresolved_unacknowledged_success_across_pre_tick_worker_replacement() {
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<141>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["survived".to_owned()],
                    expansion: None,
                });
                // Fail persistence of Succeeded so worker retains unacknowledged report.
                coord.store_mut().fail_accept = true;
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                assert!(coord.worker().unacknowledged_report().is_some());

                let binding = coord.session_binding()?;
                let mut recovered = Coordinator::try_recover_with_context_sink(
                    coord.store().inner.clone(),
                    InMemoryPatternCatalog::new(),
                    coord.worker().clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::NoopContextSink,
                )
                .ok()?;

                // Replace recovered worker with an empty same-session worker BEFORE first tick.
                let mut empty_worker = DurableMockWorker::default();
                assert_eq!(empty_worker.bind_session(binding), Ok(()));
                *recovered.worker_mut() = empty_worker;

                // Direct command MUST still fail closed with PendingWorkerReport(j1).
                assert_eq!(recovered.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
                // First tick MUST persist the captured Succeeded report instead of marking InDoubt.
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    recovered.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::Succeeded)
                );
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        struct DropSpyWorker {
            inner: DurableMockWorker,
            drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }

        impl Drop for DropSpyWorker {
            fn drop(&mut self) {
                let _ = self.drops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        impl WorkerPort<String> for DropSpyWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                self.inner.dispatch(job)
            }

            fn send_cancel(&mut self, job: JobId, signal: crate::CancelSignal) {
                self.inner.send_cancel(job, signal);
            }

            fn producer_provenance(
                &self,
                job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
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

            fn verify_session_binding(
                &self,
                expected: SessionBinding,
            ) -> Result<(), WorkerSessionError> {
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

            fn deliver_steering_guidance(
                &mut self,
                job: JobId,
                guidance: &[crate::SteeringGuidance],
            ) {
                self.inner.deliver_steering_guidance(job, guidance);
            }
        }

        #[test]
        fn returns_foreign_worker_without_dropping() {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};

            let checked = (|| -> Option<()> {
                let a = make_running_durable_session(SessionId::const_new::<82>(), "goal-A")?;
                let b = make_running_durable_session(SessionId::const_new::<83>(), "goal-B")?;
                let binding_a = a.session_binding()?;
                let binding_b = b.session_binding()?;

                let drops = Arc::new(AtomicUsize::new(0));
                let foreign =
                    DropSpyWorker { inner: a.worker().clone(), drops: Arc::clone(&drops) };
                let mismatch = Coordinator::try_recover_with_context_sink(
                    b.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    foreign,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    b.contexts().clone(),
                    crate::event_store::NoopContextSink,
                );
                let Err((returned_worker, err)) = mismatch else {
                    return None;
                };
                assert_eq!(
                    err,
                    RuntimeError::WorkerSessionMismatch {
                        expected: Some(binding_b),
                        actual: binding_a,
                    }
                );
                assert_eq!(drops.load(Ordering::SeqCst), 0);
                assert_eq!(returned_worker.session_binding(), Some(binding_a));

                let recovered_a = Coordinator::try_recover_with_context_sink(
                    a.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    returned_worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    a.contexts().clone(),
                    crate::event_store::NoopContextSink,
                );
                assert!(recovered_a.is_ok());
                assert_eq!(drops.load(Ordering::SeqCst), 0);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn restores_persisted_cursor_past_refused_reports_for_fresh_ordered_worker() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();

                // Permanently refused Started(seq=2) advances durable cursor to 3.
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    crate::OrderedWorkerPort::new(MockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                assert!(
                    coord
                        .start_session(SessionId::const_new::<84>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::const_new::<2>(),
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                let mut rec = Coordinator::try_recover_with_context_sink(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    crate::OrderedWorkerPort::new(MockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::event_store::NoopContextSink,
                )
                .ok()?;
                assert_eq!(
                    rec.worker().orderer().next_expected_seq(j1),
                    Some(crate::JobReportSeq::const_new::<3>())
                );
                assert_eq!(
                    rec.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::const_new::<3>(),
                        report: WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec!["ok".to_owned()],
                            expansion: None,
                        },
                    }),
                    Ok(())
                );
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn restores_persisted_cursor_past_capped_dropped_reports_for_fresh_ordered_worker() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let mut coord2 = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    crate::OrderedWorkerPort::new(MockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                assert!(
                    coord2
                        .start_session(SessionId::const_new::<85>(), wf, Context::empty(), tag)
                        .is_ok()
                );
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord2.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
                    }),
                    Ok(())
                );
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let cap = symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64;
                for s in 2u64..=(cap + 1) {
                    assert_eq!(
                        coord2.worker_mut().enqueue_sequenced_report(
                            crate::SequencedWorkerReport {
                                seq: crate::JobReportSeq::try_from_u64(s)?,
                                report: WorkerReport::LateNotification {
                                    job: j1,
                                    detail: format!("late-{s}"),
                                },
                            }
                        ),
                        Ok(())
                    );
                    assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                // Next LateNotification exceeds MAX_LATE_NOTIFICATIONS_PER_JOB and is dropped.
                assert_eq!(
                    coord2.worker_mut().enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::try_from_u64(cap + 2)?,
                        report: WorkerReport::LateNotification {
                            job: j1,
                            detail: "capped-drop".to_owned(),
                        },
                    }),
                    Ok(())
                );
                assert_eq!(coord2.tick().map(|o| o.kind()), Ok(TickKind::Idle));
                let rec2 = Coordinator::try_recover_with_context_sink(
                    coord2.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    crate::OrderedWorkerPort::new(MockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord2.contexts().clone(),
                    crate::event_store::NoopContextSink,
                )
                .ok()?;
                assert_eq!(
                    rec2.worker().orderer().next_expected_seq(j1),
                    crate::JobReportSeq::try_from_u64(cap + 3)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Clone)]
        struct FailCursorStore {
            inner: InMemoryEventLogStore,
            fail_cursor: bool,
        }

        impl EventLogStore for FailCursorStore {
            fn load_snapshot(&self) -> Result<crate::EventLogSnapshot, StoreError> {
                self.inner.load_snapshot()
            }
            fn persist_accepted(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
            ) -> Result<(), StoreError> {
                self.inner.persist_accepted(event)
            }
            fn persist_accepted_with_metadata(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
                metadata: &crate::AcceptedReportMetadata,
            ) -> Result<(), StoreError> {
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
                if self.fail_cursor {
                    return Err(StoreError::Io {
                        op: crate::StoreIoOp::WriteFile,
                        kind: crate::StoreIoErrorKind::Interrupted,
                    });
                }
                self.inner.persist_job_report_cursor(job, cursor)
            }
            fn job_report_cursors(
                &self,
            ) -> std::collections::BTreeMap<JobId, crate::JobReportCursor> {
                self.inner.job_report_cursors()
            }
        }

        type FailCursorCoord = Coordinator<
            String,
            FailCursorStore,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            crate::OrderedWorkerPort<DurableMockWorker, String>,
            DeterministicEnv,
        >;

        fn setup_capped_late_notification_session() -> Option<FailCursorCoord> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let j1 = JobId::const_new::<1>();
            let tag = GuardTag::const_new::<1>();
            let mut coord = Coordinator::new(
                FailCursorStore { inner: InMemoryEventLogStore::new(), fail_cursor: false },
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                crate::OrderedWorkerPort::new(DurableMockWorker::default()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            coord.start_session(SessionId::const_new::<86>(), wf, Context::empty(), tag).ok()?;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord
                .worker_mut()
                .enqueue_sequenced_report(crate::SequencedWorkerReport {
                    seq: crate::JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
                })
                .ok()?;
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let cap = symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64;
            for s in 2u64..=(cap + 1) {
                coord
                    .worker_mut()
                    .enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: crate::JobReportSeq::try_from_u64(s)?,
                        report: WorkerReport::LateNotification {
                            job: j1,
                            detail: format!("late-{s}"),
                        },
                    })
                    .ok()?;
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            coord
                .worker_mut()
                .enqueue_sequenced_report(crate::SequencedWorkerReport {
                    seq: crate::JobReportSeq::try_from_u64(cap + 2)?,
                    report: WorkerReport::LateNotification {
                        job: j1,
                        detail: "capped-drop".to_owned(),
                    },
                })
                .ok()?;
            Some(coord)
        }

        #[test]
        fn propagates_cursor_persistence_errors_on_capped_drop_during_tick_recovery_and_sync() {
            let checked = (|| -> Option<()> {
                let capped_seq = crate::JobReportSeq::try_from_u64(
                    symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64 + 2,
                )?;
                let coord = setup_capped_late_notification_session()?;
                let mut unacked_worker = coord.worker().clone();
                assert!(unacked_worker.poll_durable_report().is_some());

                // 1. Recovery path propagates cursor persistence error and keeps report unacknowledged.
                let mut failing_store = coord.store().clone();
                failing_store.fail_cursor = true;
                let Err((returned_w, rec_err)) = Coordinator::try_recover_with_context_sink(
                    failing_store.clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    unacked_worker.clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::event_store::NoopContextSink,
                ) else {
                    return None;
                };
                assert!(matches!(rec_err, RuntimeError::Store(StoreError::Io { .. })));
                assert_eq!(returned_w.unacknowledged_report_seq(), Some(capped_seq));

                // 2. tick() capped-drop path propagates cursor persistence error without acknowledging.
                let mut tick_coord = Coordinator::try_recover_with_context_sink(
                    failing_store.clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    coord.worker().clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::event_store::NoopContextSink,
                )
                .ok()?;
                assert!(matches!(
                    tick_coord.tick(),
                    Err(RuntimeError::Store(StoreError::Io { .. }))
                ));
                assert_eq!(tick_coord.worker().unacknowledged_report_seq(), Some(capped_seq));

                // 3. sync_worker_after_mut path (via worker_mut() + tick()) propagates cursor error.
                let mut sync_coord = Coordinator::try_recover_with_context_sink(
                    failing_store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    crate::OrderedWorkerPort::new(DurableMockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                    crate::event_store::NoopContextSink,
                )
                .ok()?;
                *sync_coord.worker_mut() = unacked_worker;
                assert!(matches!(
                    sync_coord.tick(),
                    Err(RuntimeError::Store(StoreError::Io { .. }))
                ));
                assert_eq!(sync_coord.worker().unacknowledged_report_seq(), Some(capped_seq));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn swapped_ordered_worker_advances_cursor_when_buffered_report_commits() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    crate::OrderedWorkerPort::new(DurableMockWorker::default()),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<89>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // W1 holds unacknowledged Started(seq=1).
                let mut w1 = coord.worker().clone();
                w1.enqueue_sequenced_report(crate::SequencedWorkerReport {
                    seq: crate::JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job: j1 },
                })
                .ok()?;
                assert!(w1.poll_durable_report().is_some());

                // W2 is a replacement ordered wrapper with Succeeded(seq=2) buffered ahead.
                let mut w2 = coord.worker().clone();
                w2.enqueue_sequenced_report(crate::SequencedWorkerReport {
                    seq: crate::JobReportSeq::const_new::<2>(),
                    report: WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: None,
                    },
                })
                .ok()?;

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

                // Tick 1 commits W1's Started(1) and advances W2's cursor to 2, releasing seq=2.
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));
                // Tick 2 commits W2's released Succeeded(2); Tick 3 completes.
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(rec.view().job(j1).map(JobRecord::phase), Some(JobPhase::Succeeded));
                assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn verify_recovered_contexts_against_sink_reports_missing_context_id() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let mut coord = make_coordinator(1);
                drop(
                    coord
                        .start_session(SessionId::const_new::<97>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                let mut sink = crate::event_store::NoopContextSink;
                let err = crate::coordinator::verify_recovered_contexts_against_sink(
                    coord.view(),
                    &ContextStore::<String>::new(),
                    &mut sink,
                );
                assert!(matches!(err, Err(RuntimeError::IncompleteContextRecovery(_))));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[cfg(feature = "serde")]
    mod try_recover_with_durable_contexts {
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
            fn producer_provenance(
                &self,
                job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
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
            fn deliver_steering_guidance(
                &mut self,
                job: JobId,
                guidance: &[crate::SteeringGuidance],
            ) {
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
                    RuntimeError::WorkerSessionMismatch {
                        expected: Some(binding_b),
                        actual: binding_a,
                    }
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
    }

    mod try_with_run_salt {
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

            fn producer_provenance(
                &self,
                job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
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

            fn verify_session_binding(
                &self,
                expected: SessionBinding,
            ) -> Result<(), WorkerSessionError> {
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

            fn deliver_steering_guidance(
                &mut self,
                job: JobId,
                guidance: &[crate::SteeringGuidance],
            ) {
                self.inner.deliver_steering_guidance(job, guidance);
            }
        }

        #[test]
        fn preserves_coordinator_and_worker_without_dropping_after_start() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let drops = Arc::new(AtomicUsize::new(0));
                let spy = DropSpyWorker {
                    inner: DurableMockWorker::default(),
                    drops: Arc::clone(&drops),
                };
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
    }

    mod with_run_salt {
        use super::*;

        fn start_salted_run(salt: Option<crate::domain::SessionRunSalt>) -> Option<DurableCoord> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let sid = SessionId::const_new::<1>();
            let base = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                DurableMockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            let mut coord = match salt {
                Some(s) => base.with_run_salt(s).ok()?,
                None => base,
            };
            assert_eq!(coord.run_salt(), salt);
            drop(coord.start_session(sid, wf, Context::empty(), tag).ok()?);
            Some(coord)
        }

        #[test]
        fn disambiguates_identical_independent_runs() {
            let checked = (|| -> Option<()> {
                let salt_1 = crate::domain::SessionRunSalt::const_new::<1>();
                let salt_2 = crate::domain::SessionRunSalt::const_new::<2>();
                let run_1 = start_salted_run(Some(salt_1))?;
                let run_2 = start_salted_run(Some(salt_2))?;
                let unsalted = start_salted_run(None)?;

                let (b1, b2, b0) = (
                    run_1.session_binding()?,
                    run_2.session_binding()?,
                    unsalted.session_binding()?,
                );
                assert_ne!(b1, b2);
                assert_ne!(b1, b0);
                assert_ne!(b2, b0);

                assert_eq!(
                    DurableCoord::verify_worker_binding(
                        run_2.store(),
                        run_2.contexts(),
                        run_1.worker(),
                    ),
                    Err(RuntimeError::WorkerSessionMismatch { expected: Some(b2), actual: b1 })
                );
                assert_eq!(
                    Coordinator::recover(
                        run_1.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        unsalted.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        run_1.contexts().clone(),
                    )
                    .err(),
                    Some(RuntimeError::WorkerSessionMismatch { expected: Some(b1), actual: b0 })
                );
                assert_eq!(
                    Coordinator::recover(
                        unsalted.store().clone(),
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        run_1.worker().clone(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        unsalted.contexts().clone(),
                    )
                    .err(),
                    Some(RuntimeError::WorkerSessionMismatch { expected: Some(b0), actual: b1 })
                );
                assert_eq!(
                    DurableCoord::verify_worker_binding(
                        run_1.store(),
                        run_1.contexts(),
                        run_1.worker(),
                    ),
                    Ok(Some(b1))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_reconfiguration_after_start_and_recovery() {
            let checked = (|| -> Option<()> {
                let salt_1 = crate::domain::SessionRunSalt::const_new::<1>();
                let salt_2 = crate::domain::SessionRunSalt::const_new::<2>();
                let run_1 = start_salted_run(Some(salt_1))?;
                let b1 = run_1.session_binding()?;
                let rec_1 = Coordinator::recover(
                    run_1.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    run_1.worker().clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    run_1.contexts().clone(),
                )
                .ok()?;
                assert_eq!(rec_1.run_salt(), Some(salt_1));
                assert_eq!(rec_1.session_binding(), Some(b1));
                assert_eq!(
                    rec_1.with_run_salt(salt_2).err(),
                    Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                );
                assert_eq!(
                    run_1.with_run_salt(salt_2).err(),
                    Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod run_salt {
        use super::*;

        #[test]
        fn reflects_configured_and_recovered_persisted_salt() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let sid = SessionId::const_new::<84>();
                let salt = crate::domain::SessionRunSalt::const_new::<99>();

                let unsalted = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                assert_eq!(unsalted.run_salt(), None);

                let mut salted = unsalted.with_run_salt(salt).ok()?;
                assert_eq!(salted.run_salt(), Some(salt));
                drop(salted.start_session(sid, wf, Context::empty(), tag).ok()?);
                assert_eq!(salted.run_salt(), Some(salt));

                let recovered = Coordinator::recover(
                    salted.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    salted.worker().clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    salted.contexts().clone(),
                )
                .ok()?;
                assert_eq!(recovered.run_salt(), Some(salt));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod resolve_in_doubt_cancelled {
        use super::*;

        #[test]
        fn rejects_foreign_bound_worker_and_propagates_store_persistence_error() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let mut a = make_running_durable_session(SessionId::const_new::<124>(), "goal-a")?;
                let b = make_running_durable_session(SessionId::const_new::<125>(), "goal-b")?;
                let binding_a = a.session_binding()?;
                let binding_b = b.session_binding()?;
                *a.worker_mut() = b.worker().clone();
                assert_eq!(
                    a.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::WorkerSessionMismatch {
                        expected: Some(binding_a),
                        actual: binding_b,
                    })
                );

                // Store persistence error propagates from resolve_in_doubt_cancelled.
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let mut coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<126>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                drop(coord.request_cancel(j1).ok()?);
                drop(coord.mark_in_doubt(j1).ok()?);
                coord.store_mut().fail_accept = true;
                assert!(matches!(
                    coord.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::Store(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn resolves_orphaned_cancelled_in_doubt_job_and_frees_capacity() {
            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let mut before = make_running_durable_session(SessionId::const_new::<85>(), "g")?;
                assert_eq!(
                    before.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::WorkerStillOwnsJob(j1))
                );
                drop(before.request_cancel(j1).ok()?);
                assert_eq!(
                    before.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::WorkerStillOwnsJob(j1))
                );

                // Recover with a fresh unowning worker -> tick marks j1 InDoubt.
                let mut after = Coordinator::recover(
                    before.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    before.contexts().clone(),
                )
                .ok()?;
                assert_eq!(
                    after.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                        job: j1,
                        phase: JobPhase::Running,
                    }))
                );
                assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
                assert_eq!(after.view().job(j1).map(JobRecord::is_cancel_requested), Some(true));
                assert_eq!(after.view().admission_count(), 1);
                assert_eq!(
                    after.resolve_in_doubt_cancelled(JobId::const_new::<99>()),
                    Err(RuntimeError::Kernel(KernelError::UnknownJob(JobId::const_new::<99>())))
                );

                // Pending unacknowledged report blocks resolve_in_doubt_cancelled.
                after.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(
                    after.worker_mut().poll_durable_report(),
                    Some(WorkerReport::Started { job: j1 })
                );
                assert_eq!(
                    after.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(after.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

                // Now resolve_in_doubt_cancelled terminates j1 as Cancelled and frees capacity.
                let cancelled = after.resolve_in_doubt_cancelled(j1).ok()?;
                assert!(matches!(
                    cancelled.payload(),
                    Fact::JobCancelled { job, .. } if *job == j1
                ));
                assert_eq!(after.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
                assert_eq!(after.view().admission_count(), 0);
                assert_eq!(
                    after.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition {
                        job: j1,
                        phase: JobPhase::Cancelled,
                    }))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_uncancelled_in_doubt_job_with_cancel_not_requested() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut uncancelled = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    uncancelled
                        .start_session(SessionId::const_new::<86>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(uncancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(uncancelled.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let mut uncancelled_rec = Coordinator::recover(
                    uncancelled.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    uncancelled.contexts().clone(),
                )
                .ok()?;
                assert_eq!(uncancelled_rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    uncancelled_rec.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::Kernel(KernelError::CancelNotRequested(j1)))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[test]
    fn start_session_rejects_fresh_coordinator_on_non_empty_store() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let seed = Context::try_new(vec!["seed".to_owned()]).ok()?;

            let mut first = make_coordinator(1);
            drop(
                first
                    .start_session(SessionId::const_new::<1>(), wf.clone(), seed.clone(), tag)
                    .ok()?,
            );
            let existing_store = first.store().clone();
            let existing_contexts = first.contexts().clone();

            // A fresh coordinator paired with a non-empty store must fail closed repeatedly
            // without interning contexts, advancing EventIds, or writing a second session.
            let mut fresh = Coordinator::new(
                existing_store.clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            for _ in 0..3 {
                assert_eq!(
                    fresh
                        .start_session(SessionId::const_new::<2>(), wf.clone(), seed.clone(), tag,),
                    Err(RuntimeError::StoreNotEmpty)
                );
                assert!(fresh.contexts().is_empty());
                assert_eq!(fresh.store().accepted().len(), 1);
            }

            // Recovering the same store succeeds and preserves Session 1.
            let recovered = Coordinator::recover(
                existing_store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                existing_contexts,
            );
            assert_eq!(
                recovered.ok().and_then(|c| c.view().session_id()),
                Some(SessionId::const_new::<1>())
            );

            // A rejected-only store is also rejected for fresh start_session, while recover allows starting.
            let mut rej_only_store = InMemoryEventLogStore::new();
            rej_only_store.persist_rejected(EventId::try_new(1, 1).ok()?, "prior").ok()?;
            let mut fresh_rej = Coordinator::new(
                rej_only_store.clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            assert_eq!(
                fresh_rej.start_session(SessionId::const_new::<1>(), wf.clone(), seed.clone(), tag),
                Err(RuntimeError::StoreNotEmpty)
            );

            let mut recovered_rej = Coordinator::recover(
                rej_only_store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            )
            .ok()?;
            let started =
                recovered_rej.start_session(SessionId::const_new::<1>(), wf, seed, tag).ok()?;
            assert_eq!(started.id(), EventId::try_new(1, 2).ok()?);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn record_too_large_on_context_sink_retires_succeeded_without_wedging() {
        struct SizeLimitedContextSink {
            max_item_bytes: usize,
        }

        impl crate::event_store::ContextStoreSink<String> for SizeLimitedContextSink {
            fn persist_context(
                &mut self,
                _id: symbiote_context::ContextId,
                context: &Context<String>,
            ) -> Result<(), StoreError> {
                let total: usize = context.items().iter().map(String::len).sum();
                if total > self.max_item_bytes {
                    return Err(StoreError::RecordTooLarge {
                        actual: total,
                        limit: self.max_item_bytes,
                    });
                }
                Ok(())
            }
        }

        let checked = (|| -> Option<()> {
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

            let mut ctx_coord = Coordinator::with_context_sink(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
                SizeLimitedContextSink { max_item_bytes: 16 },
            );
            drop(
                ctx_coord
                    .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                    .ok()?,
            );
            assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            ctx_coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(ctx_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            ctx_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["this-context-exceeds-16-bytes".to_owned()],
                expansion: None,
            });
            let ctx_failed = ctx_coord.tick().ok()?;
            assert!(matches!(
                ctx_failed,
                TickOutcome::Progressed(ref acc)
                    if matches!(
                        acc.payload(),
                        Fact::JobFailed { job, reason: FailureKind::ValidationRejected, .. }
                            if *job == j1
                    )
            ));
            assert_eq!(ctx_coord.view().admission_count(), 0);
            assert_eq!(ctx_coord.tick(), Ok(TickOutcome::Idle));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct SelectiveTooLargeStore {
        inner: InMemoryEventLogStore,
        fail_accepted_success: bool,
        fail_rejected: bool,
    }

    impl EventLogStore for SelectiveTooLargeStore {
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
            if self.fail_accepted_success && matches!(event.payload(), Fact::JobSucceeded { .. }) {
                return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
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
            self.persist_rejected_with_cursor(id, reason, None)
        }

        fn persist_rejected_with_cursor(
            &mut self,
            id: EventId,
            reason: &str,
            cursor: Option<(JobId, crate::JobReportCursor)>,
        ) -> Result<(), StoreError> {
            if self.fail_rejected {
                return Err(StoreError::RecordTooLarge { actual: 5_000_000, limit: 4_194_304 });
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

    #[test]
    fn record_too_large_fallback_reuses_event_id_and_restricts_to_accepted_success() {
        let checked = (|| -> Option<()> {
            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

            // 1. Accepted JobSucceeded RecordTooLarge falls back reusing the exact uncommitted EventId (2:2).
            let mut coord = Coordinator::new(
                SelectiveTooLargeStore {
                    inner: InMemoryEventLogStore::new(),
                    fail_accepted_success: true,
                    fail_rejected: false,
                },
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            drop(
                coord
                    .start_session(SessionId::const_new::<1>(), wf.clone(), Context::empty(), tag)
                    .ok()?,
            );
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            let started = coord.tick().ok()?;
            assert!(
                matches!(started, TickOutcome::Progressed(ref acc) if acc.id() == EventId::try_new(2, 1).ok()?)
            );
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["huge".to_owned()],
                expansion: None,
            });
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

            // 2. Refused ReportSuccess hitting RecordTooLarge on persist_rejected must NOT kill a Submitted job.
            let mut ref_coord = Coordinator::new(
                SelectiveTooLargeStore {
                    inner: InMemoryEventLogStore::new(),
                    fail_accepted_success: false,
                    fail_rejected: true,
                },
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            drop(
                ref_coord
                    .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                    .ok()?,
            );
            assert_eq!(ref_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(ref_coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            ref_coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["premature".to_owned()],
                expansion: None,
            });
            assert!(matches!(
                ref_coord.tick(),
                Err(RuntimeError::Store(StoreError::RecordTooLarge { .. }))
            ));
            assert_eq!(ref_coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Submitted));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct InvalidContextSink;

    impl crate::event_store::ContextStoreSink<String> for InvalidContextSink {
        fn persist_context(
            &mut self,
            _id: symbiote_context::ContextId,
            context: &Context<String>,
        ) -> Result<(), StoreError> {
            if context.items().len() >= 4 {
                return Err(StoreError::InvalidRecord(
                    crate::InvalidRecordReason::RoundTripMismatch,
                ));
            }
            Ok(())
        }
    }

    #[test]
    fn composite_entry_retires_cleanly_on_invalid_record_without_wedging() {
        let checked = (|| -> Option<()> {
            let tag = GuardTag::const_new::<1>();
            let child = sequence(vec![CapabilityId::const_new::<9>()]).ok()?;
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let p3 = PlaceId::const_new::<3>();
            let p4 = PlaceId::const_new::<4>();
            let p5 = PlaceId::const_new::<5>();
            let p6 = PlaceId::const_new::<6>();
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
                vec![p5],
                CapabilityId::const_new::<3>(),
            )
            .ok()?;
            let t4 = Transition::try_composite(
                TransitionId::const_new::<4>(),
                vec![InputPort::dependency(p4, None), InputPort::dependency(p5, None)],
                vec![p6],
                child,
            )
            .ok()?;
            let wf = WorkflowNet::try_new(
                PetriNet::try_new(vec![p1, p2, p3, p4, p5, p6], vec![t1, t2, t3, t4]).ok()?,
                p1,
                p6,
                Vec::new(),
            )
            .ok()?;

            let mut coord = Coordinator::with_context_sink(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
                ContextStore::<String>::new(),
                InvalidContextSink,
            );
            let init = Context::try_new(vec!["root".to_owned()]).ok()?;
            drop(coord.start_session(SessionId::const_new::<1>(), wf, init, tag).ok()?);
            let mut saw_invalid_rejection = false;
            for _ in 0..32 {
                match coord.tick().ok()? {
                    TickOutcome::Progressed(acc) => {
                        if let Fact::JobSubmitted { job, .. } = acc.payload() {
                            let delta = format!("d-{}", job.as_u64());
                            coord
                                .worker_mut()
                                .reports
                                .push_back(WorkerReport::Started { job: *job });
                            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                                job: *job,
                                outcome: tag,
                                context_delta: vec![delta],
                                expansion: None,
                            });
                        } else if matches!(
                            acc.payload(),
                            Fact::CompositeEntryRejected {
                                reason: CompositeEntryRejectionReason::InvalidRecord,
                                ..
                            }
                        ) {
                            saw_invalid_rejection = true;
                        }
                    }
                    TickOutcome::Idle => break,
                    _ => {}
                }
            }
            assert!(saw_invalid_rejection);
            assert_eq!(coord.tick(), Ok(TickOutcome::Idle));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone)]
    struct FloodDurableWorker {
        session: WorkerSessionSlot,
        reports: VecDeque<WorkerReport<String>>,
        unacked: Option<WorkerReport<String>>,
        acked: usize,
    }

    impl FloodDurableWorker {
        fn new() -> Self {
            Self {
                session: WorkerSessionSlot::new(),
                reports: VecDeque::new(),
                unacked: None,
                acked: 0,
            }
        }
    }

    impl WorkerPort<String> for FloodDurableWorker {
        fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

        fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
            crate::ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.unacked.take().or_else(|| self.reports.pop_front())
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            if let Some(report) = self.unacked.as_ref() {
                return Some(report.clone());
            }
            let next = self.reports.pop_front()?;
            self.unacked = Some(next.clone());
            Some(next)
        }

        fn acknowledge_report(&mut self, job: JobId) {
            if self.unacked.as_ref().is_some_and(|r| r.job_id() == job) {
                self.unacked = None;
                self.acked += 1;
            }
        }

        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            self.unacked.clone()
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

    pub(in crate::coordinator) mod tick {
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
                if self.fail_next_failure_persist
                    && matches!(event.payload(), Fact::JobFailed { .. })
                {
                    self.fail_next_failure_persist = false;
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                if self.fail_next_failure && matches!(event.payload(), Fact::JobFailed { .. }) {
                    self.fail_next_failure = false;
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
                    TransientFallbackStore {
                        inner: InMemoryEventLogStore::new(),
                        fail_next_failure: true,
                    },
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    max_env,
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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

            fn producer_provenance(
                &self,
                job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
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

            fn verify_session_binding(
                &self,
                expected: SessionBinding,
            ) -> Result<(), WorkerSessionError> {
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

            fn deliver_steering_guidance(
                &mut self,
                job: JobId,
                guidance: &[crate::SteeringGuidance],
            ) {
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<87>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().inner.reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let cancel_ev = coord.request_cancel(j1).ok()?.id();
                assert_eq!(coord.worker().cancel_tokens, vec![(j1, cancel_ev)]);

                // 1. Wrong cancel_event token is refused with CancelRequestMismatch without wedging j1.
                let wrong_ev = EventId::try_new(1, 1).ok()?;
                coord.worker_mut().inner.reports.push_back(WorkerReport::CancelAcknowledged {
                    job: j1,
                    cancel_event: wrong_ev,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.view().job(j1).map(JobRecord::phase), Some(JobPhase::Running));

                // 2. Matching token transitions Running -> CancelObserved, and recovery
                //    reconciles an unacknowledged matching token idempotently while
                //    redelivering the exact cancel_event token.
                let matching =
                    WorkerReport::CancelAcknowledged { job: j1, cancel_event: cancel_ev };
                coord.worker_mut().inner.reports.push_back(matching.clone());
                let mut w_unacked = coord.worker().clone();
                assert_eq!(w_unacked.poll_durable_report(), Some(matching));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::CancelObserved)
                );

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
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Premature late notification on a Running job still refuses cleanly.
                coord.worker_mut().reports.push_back(WorkerReport::LateNotification {
                    job: j1,
                    detail: "too early".to_owned(),
                });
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
                coord.worker_mut().reports.push_back(WorkerReport::Failed {
                    job: j1,
                    reason: FailureKind::CapabilityError,
                });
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
                assert_eq!(
                    coord.view().late_notification_count(j1),
                    Some(LateNotificationCount::MAX)
                );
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
                rec_worker.unacked = Some(WorkerReport::LateNotification {
                    job: j1,
                    detail: "recovered-excess".to_owned(),
                });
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<414>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                // Create 9 retired jobs via InDoubt -> RetryEvidence -> RetryJob.
                let mut current = JobId::const_new::<1>();
                let mut retired = Vec::new();
                for step in 1u64..=9 {
                    if step == 1 {
                        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    }
                    assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                    drop(coord.mark_in_doubt(current).ok()?);
                    let ev =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(step)?);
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<415>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                        .start_session(
                            SessionId::const_new::<416>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // Queue 18 distinct typed RetryEvidence reports followed by a healthy Reconciled.
                for idx in 1u64..=18 {
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(idx)?);
                    coord
                        .worker_mut()
                        .reports
                        .push_back(WorkerReport::RetryEvidence { job: j1, evidence });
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
                    let evidence =
                        RetrySafetyEvidence::typed_semantics(RetryWitnessId::try_from_u64(idx)?);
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Failed {
                    job: j1,
                    reason: FailureKind::CapabilityError,
                });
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
                    w.unacked = Some(WorkerReport::LateNotification {
                        job: j1,
                        detail: "reconcile-1".to_owned(),
                    });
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

        pub(in crate::coordinator) fn make_flood_split_wf()
        -> Option<WorkflowNet<CapabilityId, GuardTag>> {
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
            let net = PetriNet::try_new(
                vec![p_in, p_a, p_b, p_out, p_term],
                vec![t_split, t_main, t_side],
            )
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<142>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                assert_eq!(
                    coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::CancelObserved)
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<88>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                before.worker_mut().reports.push_back(WorkerReport::Failed {
                    job: j3,
                    reason: FailureKind::CapabilityError,
                });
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
                assert_eq!(
                    recovered.view().job(j2).map(JobRecord::phase),
                    Some(JobPhase::Succeeded)
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                drop(
                    before
                        .start_session(SessionId::const_new::<91>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                assert_eq!(
                    recovered.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::Succeeded)
                );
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
                recovered2.pending_reports.push_front(
                    super::super::super::PendingWorkerReport::new(
                        WorkerReport::Started { job: j1 },
                        None,
                        false,
                    ),
                );

                assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert!(recovered2.worker().unacked.is_some());
                assert_eq!(recovered2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    recovered2.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::Succeeded)
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<96>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                let w3 = DurableMockWorker {
                    session: coord.worker().session,
                    ..DurableMockWorker::default()
                };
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

                let prebound_empty = DurableMockWorker {
                    session: coord.worker().session,
                    ..DurableMockWorker::default()
                };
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
                assert_eq!(
                    cancel_coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::Cancelled)
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<99>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
            fn producer_provenance(
                &self,
                _job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<101>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<102>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                replacement
                    .bind_session_with_context(coord.session_binding()?, &Context::empty())
                    .ok()?;
                replacement.restore_job_cursor(j1, crate::JobReportCursor::Next(s2));
                assert_eq!(
                    replacement.enqueue_sequenced_report(crate::SequencedWorkerReport {
                        seq: s2,
                        report: WorkerReport::Started { job: j1 },
                    }),
                    Ok(())
                );
                assert_eq!(
                    replacement.poll_durable_report(),
                    Some(WorkerReport::Started { job: j1 })
                );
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
        fn worker_replacement_preserves_unpersisted_pending_success_across_cancel_and_direct_commands()
         {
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
                coord
                    .start_session(SessionId::const_new::<92>(), wf, Context::empty(), tag)
                    .ok()?;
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
                let replacement = DurableMockWorker {
                    session: coord.worker().session,
                    ..DurableMockWorker::default()
                };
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
                vec![
                    InputPort::dependency(p_left_done, None),
                    InputPort::dependency(p_right_done, None),
                ],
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
                let side_job = coord
                    .worker()
                    .dispatched
                    .iter()
                    .find(|d| d.input.capability().as_u16() == 2)?
                    .job_id;
                let main_job = coord
                    .worker()
                    .dispatched
                    .iter()
                    .find(|d| d.input.capability().as_u16() == 3)?
                    .job_id;

                coord.worker_mut().reports.push_back(WorkerReport::Started { job: side_job });
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: main_job });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: side_job,
                    outcome: tag,
                    context_delta: vec![SizedBytesItem {
                        tag: 2,
                        bytes: MAX_CONTEXT_TOTAL_BYTES / 2 + 1,
                    }],
                    expansion: None,
                });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let ctx_len_before = coord.contexts().len();
                let side_acks_before =
                    coord.worker().acked.iter().filter(|&&job| job == side_job).count();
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<126>(), wf, Context::empty(), tag)
                        .ok()?,
                );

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
                                coord
                                    .worker_mut()
                                    .reports
                                    .push_back(WorkerReport::Started { job: *job });
                                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                                    job: *job,
                                    outcome: tag,
                                    context_delta: delta,
                                    expansion: None,
                                });
                            }
                            Fact::JobFailed {
                                job,
                                reason: FailureKind::ValidationRejected,
                                ..
                            } if coord.view().job(*job)?.capability.as_u16() == 4 => {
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
                assert!(
                    coord.worker().dispatched.iter().all(|d| d.input.capability().as_u16() != 4)
                );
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
                apply(Command::SubmitJob {
                    job,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                })?;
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
                apply(Command::SubmitJob {
                    job,
                    deadline_epoch_ms: None,
                    producer_descriptor_id: None,
                })?;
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
                assert_eq!(
                    coord.worker().acked.iter().filter(|&&j| j == j4).count(),
                    acks_before + 1
                );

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
                    TestCoord::composite_rejection_reason_for_store_error(
                        &StoreError::RecordTooLarge { actual: 10, limit: 5 }
                    ),
                    Some(CompositeEntryRejectionReason::RecordTooLarge)
                );
                assert_eq!(
                    TestCoord::composite_rejection_reason_for_store_error(
                        &StoreError::InvalidRecord(crate::InvalidRecordReason::SerializationFailed)
                    ),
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
                    StoreError::UnsupportedOperation(
                        crate::StoreUnsupportedOperation::JobReportCursor,
                    ),
                    StoreError::CausalViolation(crate::StoreCausalViolation::InvalidCausalEvent {
                        id: ev_id,
                        kind: crate::StoreCausalRefusalKind::MissingCause,
                    }),
                    StoreError::ContextIntegrity(
                        crate::StoreContextIntegrityError::MissingDurableContext(
                            symbiote_context::ContextId::const_new::<1>(),
                        ),
                    ),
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
                    assert_eq!(
                        TestCoord::composite_rejection_reason_for_store_error(&non_record),
                        None
                    );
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
                if matches!(event.payload(), Fact::CompositeEntered { .. })
                    && let Some(err) = self.fail_composite_with.take()
                {
                    return Err(err);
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

        #[test]
        fn composite_entry_maps_store_errors_and_falls_back_on_record_too_large() {
            let checked = (|| -> Option<()> {
                let wf = control_only_composite_workflow()?;
                let tag = GuardTag::const_new::<1>();

                // 1) CompositeEntered RecordTooLarge falls back to RejectCompositeEntry.
                let mut too_large = Coordinator::new(
                    CompositeFaultStore {
                        inner: InMemoryEventLogStore::new(),
                        fail_composite_with: Some(StoreError::RecordTooLarge {
                            actual: 100,
                            limit: 50,
                        }),
                    },
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    too_large
                        .start_session(
                            SessionId::const_new::<101>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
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
                        .start_session(
                            SessionId::const_new::<102>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<104>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert!(matches!(
                    coord.tick(),
                    Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))
                ));
                assert!(matches!(
                    coord.tick(),
                    Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))
                ));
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<105>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                            .apply_coordinator_command(
                                symbiote_kernel::Command::RecordLateNotification {
                                    job: j2,
                                    detail: format!("late-{i}"),
                                },
                            )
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<106>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // is_capped_retry_evidence: unknown job and non-InDoubt (Submitted) job return false.
                let retry_ev =
                    RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<4>());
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
                        &WorkerReport::<String>::CancelAcknowledged {
                            job: j1,
                            cancel_event: probe_ev,
                        },
                    ),
                    Ok((
                        symbiote_kernel::Command::AcknowledgeCancel {
                            job: j1,
                            cancel_event: probe_ev,
                        },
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
        fn has_ready_structural_work_detects_pending_expansion_composite_entry_and_composite_exit()
        {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                // 1) Ready composite entry & ready composite exit.
                let comp_wf = control_only_composite_workflow()?;
                let mut comp = make_coordinator(1);
                drop(
                    comp.start_session(
                        SessionId::const_new::<108>(),
                        comp_wf,
                        Context::empty(),
                        tag,
                    )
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
                drop(
                    exp.start_session(SessionId::const_new::<109>(), seq_wf, Context::empty(), tag)
                        .ok()?,
                );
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
                        .start_session(
                            SessionId::const_new::<110>(),
                            comp_wf2,
                            Context::empty(),
                            tag,
                        )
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

            fn producer_provenance(
                &self,
                _job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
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

            fn deliver_steering_guidance(
                &mut self,
                _job: JobId,
                _guidance: &[crate::SteeringGuidance],
            ) {
            }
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
                assert_eq!(
                    coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::CancelObserved)
                );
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

        fn make_clocked_cancel_observed_no_job_deadline(
            session: SessionId,
        ) -> Option<ClockedCoord> {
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
        fn overdue_cancel_observed_without_job_deadline_errors_after_wait_and_accepts_late_terminal()
         {
            use symbiote_kernel::EpochMillis;

            let checked = (|| -> Option<()> {
                let j1 = JobId::const_new::<1>();
                let mut coord =
                    make_clocked_cancel_observed_no_job_deadline(SessionId::const_new::<113>())?;
                assert_eq!(
                    coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::CancelObserved)
                );

                // Before MAX_CANCEL_TERMINAL_WAIT_MILLIS: blocked on both tick and tick_drain_only.
                coord.worker_mut().owned.insert(j1);
                coord.worker_mut().now = Some(EpochMillis::from_millis(
                    1_000 + crate::MAX_CANCEL_TERMINAL_WAIT_MILLIS - 1,
                ));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Blocked));

                // At MAX_CANCEL_TERMINAL_WAIT_MILLIS: returns CancelTerminalOverdue while keeping
                // Job in CancelObserved and capacity occupied.
                coord.worker_mut().now =
                    Some(EpochMillis::from_millis(1_000 + crate::MAX_CANCEL_TERMINAL_WAIT_MILLIS));
                assert_eq!(coord.tick(), Err(RuntimeError::CancelTerminalOverdue(j1)));
                assert_eq!(coord.tick_drain_only(), Err(RuntimeError::CancelTerminalOverdue(j1)));
                assert_eq!(
                    coord.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::CancelObserved)
                );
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
                let coord =
                    make_clocked_cancel_observed_no_job_deadline(SessionId::const_new::<115>())?;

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
                drop(
                    coord
                        .start_session(SessionId::const_new::<114>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                coord.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged {
                    job: j2,
                    cancel_event: cancel_ev,
                });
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
    }

    mod tick_drain_only {
        use super::*;

        #[test]
        fn drains_in_flight_job_without_submitting_queued_created_jobs() {
            let checked = (|| -> Option<()> {
                let wf =
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                        .ok()?;
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                let tag = GuardTag::const_new::<1>();
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );

                // Create and submit Job 1 via normal ticks.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.worker().dispatched.len(), 1);
                let j1 = JobId::const_new::<1>();

                // While Job 1 is Submitted with no report yet, tick_drain_only returns Blocked.
                assert_eq!(
                    coord.tick_drain_only(),
                    Ok(TickOutcome::Blocked(
                        BlockedCounts::try_new(
                            AdmissionCount::const_new::<1>(),
                            CreatedJobCount::const_new::<0>(),
                        )
                        .ok()?
                    ))
                );

                // Deliver Started and Succeeded for Job 1 during drain-only mode.
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["step-1".to_owned()],
                    expansion: None,
                });
                assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                // Materializes step-2 as Created (structural step), then refuses submission!
                assert_eq!(coord.tick_drain_only().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.tick_drain_only(),
                    Ok(TickOutcome::Blocked(
                        BlockedCounts::try_new(
                            AdmissionCount::const_new::<0>(),
                            CreatedJobCount::const_new::<1>(),
                        )
                        .ok()?
                    ))
                );
                assert_eq!(coord.worker().dispatched.len(), 1);
                assert_eq!(
                    coord.view().job(JobId::const_new::<2>()).map(JobRecord::phase),
                    Some(JobPhase::Created)
                );

                // Store failure propagates cleanly from tick_drain_only.
                let mut failing = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                let one_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                drop(
                    failing
                        .start_session(SessionId::const_new::<2>(), one_wf, Context::empty(), tag)
                        .ok()?,
                );
                failing.store_mut().fail_accept = true;
                assert!(matches!(failing.tick_drain_only(), Err(RuntimeError::Store(_))));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod tick_with_mode {
        use super::*;

        #[test]
        fn routes_normal_to_submit_and_drain_only_to_quiesce() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::new(),
                );
                let tag = GuardTag::const_new::<1>();
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );

                // Materialize Job 1 in DrainOnly mode, then verify DrainOnly does NOT submit it.
                assert_eq!(
                    coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                    Ok(TickKind::Progressed)
                );
                assert_eq!(
                    coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                    Ok(TickKind::Blocked)
                );
                assert_eq!(coord.worker().dispatched.len(), 0);

                // Normal mode submits Job 1; DrainOnly completes once reports arrive.
                assert_eq!(
                    coord.tick_with_mode(TickMode::Normal).map(|o| o.kind()),
                    Ok(TickKind::Progressed)
                );
                assert_eq!(coord.worker().dispatched.len(), 1);
                let j1 = JobId::const_new::<1>();
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["done".to_owned()],
                    expansion: None,
                });
                assert_eq!(
                    coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                    Ok(TickKind::Progressed)
                );
                assert_eq!(
                    coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                    Ok(TickKind::Progressed)
                );
                assert_eq!(
                    coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                    Ok(TickKind::Completed)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn reports_stuck_in_drain_only_mode_when_data_token_guard_is_unmatched() {
            let checked = (|| -> Option<()> {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let t1 = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, Some(GuardTag::const_new::<2>()))],
                    vec![p2],
                    CapabilityId::const_new::<1>(),
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2], vec![t1]).ok()?;
                let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;
                let mut coord = make_coordinator(1);
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<107>(),
                            wf,
                            Context::empty(),
                            GuardTag::const_new::<1>(),
                        )
                        .ok()?,
                );
                assert_eq!(
                    coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
                    Ok(TickKind::Stuck)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn avoids_duplicating_already_queued_pending_report_on_worker_mut_and_tracks_fresh_swap() {
            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();

                // 1. Transient store failure queues pending report; worker_mut keeps identical
                //    unacknowledged report, and next tick deduplicates it instead of pushing twice.
                let mut coord = Coordinator::new(
                    FailingStore::new(false, false, false),
                    InMemoryPatternCatalog::new(),
                    DurableMockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(
                            SessionId::const_new::<127>(),
                            wf.clone(),
                            Context::empty(),
                            tag,
                        )
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                coord.store_mut().fail_accept = true;
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(coord.pending_reports.len(), 1);
                coord.store_mut().fail_accept = false;
                // Access worker_mut() to trigger needs_cancel_redelivery while keeping unacked report.
                let _ = coord.worker_mut();
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert!(coord.pending_reports.is_empty());

                // 2. Swapping a previously bound worker for a fresh unbound worker marks active
                //    jobs as recovered orphans so the next tick transitions j1 to InDoubt.
                let mut fresh_swap =
                    make_running_durable_session(SessionId::const_new::<128>(), "fresh-swap-goal")?;
                *fresh_swap.worker_mut() = DurableMockWorker::default();
                assert_eq!(fresh_swap.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    fresh_swap.view().job(j1).map(JobRecord::phase),
                    Some(JobPhase::InDoubt)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn succeeded_report_propagates_context_sink_ensure_persisted_error() {
            use symbiote_context::ContextId;

            use crate::ContextStoreSink;

            struct FailAfterStartEnsureSink {
                fail_ensure: bool,
            }
            impl ContextStoreSink<String> for FailAfterStartEnsureSink {
                fn persist_context(
                    &mut self,
                    _id: ContextId,
                    _context: &Context<String>,
                ) -> Result<(), StoreError> {
                    Ok(())
                }
                fn ensure_persisted(
                    &mut self,
                    id: ContextId,
                    _context: &Context<String>,
                ) -> Result<(), StoreError> {
                    if self.fail_ensure {
                        return Err(StoreError::ContextIntegrity(
                            crate::StoreContextIntegrityError::MissingDurableContext(id),
                        ));
                    }
                    Ok(())
                }
            }

            let checked = (|| -> Option<()> {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let mut coord = Coordinator::with_context_sink(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                    FailAfterStartEnsureSink { fail_ensure: false },
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<129>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                coord.context_sink.fail_ensure = true;
                coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["delta".to_owned()],
                    expansion: None,
                });
                assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[derive(Debug, Default, Clone)]
        struct FlexStore {
            inner: InMemoryEventLogStore,
            fail_load: bool,
            accept_errs: VecDeque<StoreError>,
            reject_errs: VecDeque<StoreError>,
            cursor_errs: VecDeque<StoreError>,
            snapshot_override: Option<EventLogSnapshot>,
        }

        impl EventLogStore for FlexStore {
            fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
                if self.fail_load {
                    return Err(StoreError::Io {
                        op: crate::StoreIoOp::ReadFile,
                        kind: crate::StoreIoErrorKind::Interrupted,
                    });
                }
                if let Some(snap) = &self.snapshot_override {
                    return Ok(snap.clone());
                }
                self.inner.load_snapshot()
            }

            fn persist_accepted(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
            ) -> Result<(), StoreError> {
                if let Some(err) = self.accept_errs.pop_front() {
                    return Err(err);
                }
                self.inner.persist_accepted(event)
            }

            fn persist_accepted_with_metadata(
                &mut self,
                event: &symbiote_event_log::Accepted<Fact>,
                metadata: &crate::AcceptedReportMetadata,
            ) -> Result<(), StoreError> {
                if let Some(err) = self.accept_errs.pop_front() {
                    return Err(err);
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
                if let Some(err) = self.reject_errs.pop_front() {
                    return Err(err);
                }
                self.inner.persist_rejected(id, reason)
            }

            fn persist_rejected_with_cursor(
                &mut self,
                id: EventId,
                reason: &str,
                cursor: Option<(JobId, crate::JobReportCursor)>,
            ) -> Result<(), StoreError> {
                if let Some(err) = self.reject_errs.pop_front() {
                    return Err(err);
                }
                self.inner.persist_rejected_with_cursor(id, reason, cursor)
            }

            fn persist_job_report_cursor(
                &mut self,
                job: JobId,
                cursor: crate::JobReportCursor,
            ) -> Result<(), StoreError> {
                if let Some(err) = self.cursor_errs.pop_front() {
                    return Err(err);
                }
                self.inner.persist_job_report_cursor(job, cursor)
            }

            fn job_report_cursors(&self) -> BTreeMap<JobId, crate::JobReportCursor> {
                self.inner.job_report_cursors()
            }
        }

        #[derive(Debug, Default, Clone)]
        struct FlexContextSink {
            persist_errs: VecDeque<StoreError>,
            ensure_errs: VecDeque<StoreError>,
        }

        impl crate::ContextStoreSink<String> for FlexContextSink {
            fn persist_context(
                &mut self,
                _id: symbiote_context::ContextId,
                _context: &Context<String>,
            ) -> Result<(), StoreError> {
                if let Some(err) = self.persist_errs.pop_front() {
                    return Err(err);
                }
                Ok(())
            }

            fn ensure_persisted(
                &mut self,
                _id: symbiote_context::ContextId,
                _context: &Context<String>,
            ) -> Result<(), StoreError> {
                if let Some(err) = self.ensure_errs.pop_front() {
                    return Err(err);
                }
                Ok(())
            }
        }

        #[derive(Debug, Default, Clone)]
        struct FlexWorker {
            session: crate::WorkerSessionContextSlot<String>,
            reports: VecDeque<(WorkerReport<String>, Option<crate::JobReportSeq>)>,
            unacked: Option<(WorkerReport<String>, Option<crate::JobReportSeq>)>,
            owned: BTreeSet<JobId>,
            track_owned: bool,
            reject_dispatch: bool,
            recorded: Option<crate::RecordedProducer>,
        }

        impl WorkerPort<String> for FlexWorker {
            fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
                if self.reject_dispatch {
                    return Err(WorkerError::DispatchRejected("flex dispatch reject".to_owned()));
                }
                if self.track_owned {
                    let _ = self.owned.insert(job.job_id);
                }
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                self.reports.pop_front().map(|(r, _)| r)
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                if let Some((report, _)) = &self.unacked {
                    return Some(report.clone());
                }
                let next = self.reports.pop_front()?;
                let report = next.0.clone();
                self.unacked = Some(next);
                Some(report)
            }

            fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<String>> {
                None
            }

            fn acknowledge_report(&mut self, job: JobId) {
                if self.unacked.as_ref().is_some_and(|(r, _)| r.job_id() == job) {
                    self.unacked = None;
                }
            }

            fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                self.unacked.as_ref().map(|(r, _)| r.clone())
            }

            fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
                self.unacked.as_ref().and_then(|(_, seq)| *seq)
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
                None
            }

            fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
                None
            }

            fn producer_provenance(
                &self,
                _job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
                self.recorded.clone().map_or(
                    crate::ProducerProvenance::Synthetic,
                    crate::ProducerProvenance::Recorded,
                )
            }

            fn session_binding(&self) -> Option<SessionBinding> {
                self.session.binding()
            }

            fn session_initial_context(&self) -> Option<&Context<String>> {
                self.session.initial_context()
            }

            fn retention_state(&self) -> crate::WorkerRetentionState {
                if self.unacked.is_some() || !self.reports.is_empty() || !self.owned.is_empty() {
                    crate::WorkerRetentionState::RetainingWork
                } else {
                    crate::WorkerRetentionState::Clean
                }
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
                let retention = self.retention_state();
                self.session.bind_or_verify_binding_with_state(binding, retention)
            }

            fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: crate::JobReportCursor) {}

            fn deliver_steering_guidance(
                &mut self,
                _job: JobId,
                _guidance: &[crate::SteeringGuidance],
            ) {
            }

            fn verify_session_binding_with_context(
                &self,
                expected: SessionBinding,
                initial_context: &Context<String>,
            ) -> Result<(), WorkerSessionError> {
                self.session.verify_with_state(expected, initial_context, self.retention_state())
            }

            fn bind_session_with_context(
                &mut self,
                binding: SessionBinding,
                initial_context: &Context<String>,
            ) -> Result<(), WorkerSessionError> {
                self.session.bind_or_verify_with_state(
                    binding,
                    initial_context,
                    self.retention_state(),
                )
            }
        }

        type FlexCoord = Coordinator<
            String,
            FlexStore,
            InMemoryPatternCatalog<CapabilityId, GuardTag>,
            FlexWorker,
            DeterministicEnv,
            CausalFifoRanker,
            FlexContextSink,
        >;

        fn make_flex(cap: usize) -> Option<FlexCoord> {
            Some(Coordinator::with_context_sink(
                FlexStore::default(),
                InMemoryPatternCatalog::new(),
                FlexWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::try_from_usize(cap)?, CausalFifoRanker),
                ContextStore::new(),
                FlexContextSink::default(),
            ))
        }

        #[test]
        fn flex_enter_ready_composite_covers_record_too_large_backend_overflow_and_success() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let comp_wf = control_only_composite_workflow()?;

                // 1. intern_and_persist_context RecordTooLarge -> RejectCompositeEntry; Backend -> Err.
                let mut c1 = make_flex(1)?;
                drop(
                    c1.start_session(
                        SessionId::const_new::<201>(),
                        comp_wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                let io_err = StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                };
                c1.context_sink.ensure_errs.push_back(io_err);
                assert!(matches!(c1.tick(), Err(RuntimeError::Store(_))));
                c1.context_sink
                    .ensure_errs
                    .push_back(StoreError::RecordTooLarge { actual: 9, limit: 4 });
                assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // 2. EnterComposite RecordTooLarge fallback (Err then Ok), Backend Err, and normal Ok.
                let mut c2 = make_flex(1)?;
                drop(
                    c2.start_session(
                        SessionId::const_new::<202>(),
                        comp_wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                c2.store_mut().accept_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::StorageFull,
                });
                assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
                c2.store_mut()
                    .accept_errs
                    .push_back(StoreError::RecordTooLarge { actual: 9, limit: 4 });
                c2.store_mut().accept_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
                c2.store_mut()
                    .accept_errs
                    .push_back(StoreError::RecordTooLarge { actual: 9, limit: 4 });
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let mut c_ok = make_flex(1)?;
                drop(
                    c_ok.start_session(
                        SessionId::const_new::<203>(),
                        comp_wf,
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                assert_eq!(c_ok.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_enter_ready_composite_covers_context_overflow_and_missing_context_paths() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let join_wf = overflowing_composite_join_workflow()?;
                let run_join =
                    |sid, delta_a: Vec<String>, delta_b: Vec<String>| -> Option<FlexCoord> {
                        let mut c = make_flex(2)?;
                        drop(
                            c.start_session(
                                SessionId::try_from_u64(sid)?,
                                join_wf.clone(),
                                Context::empty(),
                                tag,
                            )
                            .ok()?,
                        );
                        for _ in 0..2 {
                            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        }
                        c.worker_mut().reports.extend([
                            (WorkerReport::Started { job: JobId::const_new::<1>() }, None),
                            (
                                WorkerReport::Succeeded {
                                    job: JobId::const_new::<1>(),
                                    outcome: tag,
                                    context_delta: vec!["s".to_owned()],
                                    expansion: None,
                                },
                                None,
                            ),
                        ]);
                        for _ in 0..6 {
                            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        }
                        c.worker_mut().reports.extend([
                            (WorkerReport::Started { job: JobId::const_new::<2>() }, None),
                            (
                                WorkerReport::Succeeded {
                                    job: JobId::const_new::<2>(),
                                    outcome: tag,
                                    context_delta: delta_a,
                                    expansion: None,
                                },
                                None,
                            ),
                            (WorkerReport::Started { job: JobId::const_new::<3>() }, None),
                            (
                                WorkerReport::Succeeded {
                                    job: JobId::const_new::<3>(),
                                    outcome: tag,
                                    context_delta: delta_b,
                                    expansion: None,
                                },
                                None,
                            ),
                        ]);
                        for _ in 0..4 {
                            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                        }
                        Some(c)
                    };
                let mut lim = run_join(
                    204,
                    (0..130).map(|i| format!("a{i}")).collect(),
                    (0..130).map(|i| format!("b{i}")).collect(),
                )?;
                let saved = lim.contexts.clone();
                let mut only_root = ContextStore::new();
                let _ = only_root.intern(Context::empty());
                lim.contexts = only_root;
                assert!(matches!(
                    lim.tick(),
                    Err(RuntimeError::Kernel(KernelError::MissingContext(_)))
                ));
                lim.contexts = saved;
                assert_eq!(lim.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let big = "z".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 16);
                let mut byte_lim = run_join(205, vec![big.clone()], vec![big])?;
                assert_eq!(byte_lim.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_submit_dispatch_and_succeeded_translation_cover_all_error_paths() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

                // 1. submit_and_dispatch: Recorded artifact err + ok, SubmitJob StoreErr, dispatch Err + pending_dispatch_failure Err & Ok, Owned & Unknown.
                let mut c = make_flex(1)?;
                let rec = crate::RecordedProducer::new(
                    crate::ProviderName::try_new("codex".to_owned()).ok()?,
                    None,
                    None,
                    b"prompt-bytes-long".to_vec(),
                );
                c.worker_mut().recorded = Some(rec);
                drop(
                    c.start_session(
                        SessionId::const_new::<206>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c.artifacts = crate::InMemoryArtifactStore::with_max_bytes(4);
                assert!(matches!(c.tick(), Err(RuntimeError::Artifact(_))));
                c.artifacts = crate::InMemoryArtifactStore::new();
                c.store_mut().accept_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
                c.worker_mut().reject_dispatch = true;
                assert!(matches!(c.tick(), Err(RuntimeError::Worker(_))));
                c.store_mut().accept_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::TimedOut,
                });
                assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_succeeded_translation_and_admission_cover_error_and_fallback_paths() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let wf2 =
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                        .ok()?;
                let j2 = JobId::const_new::<2>();
                let mut c2 = make_flex(1)?;
                c2.worker_mut().track_owned = true;
                drop(
                    c2.start_session(SessionId::const_new::<207>(), wf2, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                // Non-running Succeeded -> refused; then complete j1 with delta so j2 uses context ID 2.
                c2.worker_mut().reports.push_back((
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: None,
                    },
                    None,
                ));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                c2.worker_mut().reports.extend([
                    (WorkerReport::Started { job: j1 }, Some(crate::JobReportSeq::INITIAL)),
                    (
                        WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: vec!["step1".to_owned()],
                            expansion: None,
                        },
                        Some(crate::JobReportSeq::const_new::<2>()),
                    ),
                ]);
                for _ in 0..4 {
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                c2.worker_mut().reports.push_back((
                    WorkerReport::Started { job: j2 },
                    Some(crate::JobReportSeq::INITIAL),
                ));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                // MissingContext, ContextSink persist Backend, ensure_persisted Backend, DuplicateEvent, RecordTooLarge fallback.
                let succ = WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: vec!["d".to_owned()],
                    expansion: None,
                };
                c2.worker_mut()
                    .reports
                    .push_back((succ, Some(crate::JobReportSeq::const_new::<2>())));
                let saved_ctxs = c2.contexts.clone();
                let mut only_root = ContextStore::new();
                let _ = only_root.intern(Context::empty());
                c2.contexts = only_root;
                assert!(matches!(c2.tick(), Err(RuntimeError::Kernel(_))));
                c2.contexts = saved_ctxs;
                c2.context_sink.persist_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
                c2.context_sink.ensure_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::TimedOut,
                });
                assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
                // DuplicateEvent clears pending.event_id; next attempt hits RecordTooLarge -> ValidationRejected!
                let pending_id = EventId::try_new(2, 5).ok()?;
                c2.store_mut().accept_errs.push_back(StoreError::DuplicateEvent(pending_id));
                assert!(matches!(
                    c2.tick(),
                    Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))
                ));
                c2.store_mut()
                    .accept_errs
                    .push_back(StoreError::RecordTooLarge { actual: 99, limit: 10 });
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_succeeded_translation_covers_context_record_too_large_and_item_overflow() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let succ = WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["d".to_owned()],
                    expansion: None,
                };
                let mut c3 = make_flex(1)?;
                drop(
                    c3.start_session(
                        SessionId::const_new::<208>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                c3.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c3.context_sink
                    .persist_errs
                    .push_back(StoreError::RecordTooLarge { actual: 9, limit: 4 });
                c3.worker_mut().reports.push_back((succ, None));
                assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                let mut c4 = make_flex(1)?;
                drop(
                    c4.start_session(SessionId::const_new::<209>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c4.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                c4.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                c4.worker_mut().reports.push_back((
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                        expansion: None,
                    },
                    None,
                ));
                assert_eq!(c4.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c4.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_tick_capped_drops_sync_reconcile_and_orphan_sweep_cover_all_branches() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf =
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                        .ok()?;
                let (j1, j2, j3) =
                    (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
                let mut c = make_flex(1)?;
                drop(
                    c.start_session(SessionId::const_new::<210>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                // Supersede j1 into Retried (j2 replaces j1), then complete j2 so t2 is ready.
                drop(c.mark_in_doubt(j1).ok()?);
                let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<2>());
                let ev_acc = c.record_retry_evidence(j1, ev).ok()?;
                drop(c.retry_job(j1, ev_acc.id()).ok()?);
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c.worker_mut().reports.extend([
                    (
                        WorkerReport::Started { job: j2 },
                        Some(crate::JobReportSeq::const_new::<1>()),
                    ),
                    (
                        WorkerReport::Succeeded {
                            job: j2,
                            outcome: tag,
                            context_delta: Vec::new(),
                            expansion: None,
                        },
                        Some(crate::JobReportSeq::const_new::<2>()),
                    ),
                ]);
                for _ in 0..2 {
                    assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                // Fill late notification cap on Retried predecessor j1.
                for idx in 0..symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB {
                    let seq = crate::JobReportSeq::try_from_u64(1 + idx as u64)?;
                    c.worker_mut().reports.push_back((
                        WorkerReport::LateNotification { job: j1, detail: format!("l{idx}") },
                        Some(seq),
                    ));
                    assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                // 1. sync_worker_after_mut: cursor persist Err on DroppedCapped, then DroppedCapped Ok,
                //    then flood reaching MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK with Idle + structural work!
                let capped_seq = crate::JobReportSeq::try_from_u64(
                    1 + symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64,
                )?;
                let late_rep =
                    WorkerReport::LateNotification { job: j1, detail: "excess".to_owned() };
                let io_err = StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                };
                c.worker_mut().unacked = Some((late_rep.clone(), Some(capped_seq)));
                c.store_mut().cursor_errs.push_back(io_err);
                assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
                for k in 0..crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                    let seq = crate::JobReportSeq::try_from_u64(100 + k as u64)?;
                    c.worker_mut().reports.push_back((late_rep.clone(), Some(seq)));
                }
                let _ = c.worker_mut();
                // Drops capped unacked + 1023 queued, sees Idle + ready t2, breaks to CreateJob(j3)!
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                // Sequenced & unsequenced AcknowledgedPersisted in reconcile_persisted_unacknowledged_report.
                let seq1 = Some(crate::JobReportSeq::const_new::<1>());
                c.worker_mut().unacked = Some((WorkerReport::Started { job: j2 }, seq1));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let j2_ok = WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                };
                c.worker_mut().unacked = Some((j2_ok, None));
                // SubmitJob(j3) is now active -> flood reaches cap with Blocked diagnosis + cursor Err first.
                for k in 0..crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
                    let seq = crate::JobReportSeq::try_from_u64(2000 + k as u64)?;
                    c.worker_mut().reports.push_back((late_rep.clone(), Some(seq)));
                }
                c.store_mut().cursor_errs.push_back(io_err);
                assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                c.worker_mut().reports.clear();

                // 2. Duplicate retained unresolved report + mismatched unacked ack + fresh swap orphan sweep.
                c.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
                c.store_mut().accept_errs.push_back(io_err);
                assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
                let _ = c.worker_mut();
                c.worker_mut().unacked = Some((WorkerReport::InDoubt { job: j3 }, None));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                c.pending_reports.clear();
                *c.worker_mut() = FlexWorker::default();
                c.store_mut().accept_errs.push_back(io_err);
                assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c.view().job(j3).map(JobRecord::phase), Some(JobPhase::InDoubt));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_recover_and_direct_commands_cover_all_lifecycle_and_binding_branches() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();

                // 1. start_session errors (load_snapshot, ensure_persisted) & happy path.
                let mut bad_start = make_flex(1)?;
                bad_start.store_mut().fail_load = true;
                assert!(matches!(
                    bad_start.start_session(
                        SessionId::const_new::<211>(),
                        wf.clone(),
                        Context::empty(),
                        tag
                    ),
                    Err(RuntimeError::Store(_))
                ));
                let mut c = make_flex(1)?;
                c.worker_mut().track_owned = true;
                drop(
                    c.start_session(
                        SessionId::const_new::<212>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let mut other = make_flex(1)?;
                drop(
                    other
                        .start_session(SessionId::const_new::<213>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                let foreign_worker = other.worker().clone();

                // 2. Direct commands: Owned, Foreign, StoreErr, and Ok across mark_in_doubt, record_retry_evidence, retry_job, resolve_in_doubt_cancelled.
                assert_eq!(c.mark_in_doubt(j1), Err(RuntimeError::WorkerStillOwnsJob(j1)));
                let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                assert_eq!(
                    c.record_retry_evidence(j1, ev),
                    Err(RuntimeError::WorkerStillOwnsJob(j1))
                );
                assert_eq!(
                    c.retry_job(j1, EventId::try_new(1, 1).ok()?),
                    Err(RuntimeError::WorkerStillOwnsJob(j1))
                );
                assert_eq!(
                    c.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::WorkerStillOwnsJob(j1))
                );
                *c.worker_mut() = foreign_worker.clone();
                assert!(matches!(
                    c.mark_in_doubt(j1),
                    Err(RuntimeError::WorkerSessionMismatch { .. })
                ));
                assert!(matches!(
                    c.record_retry_evidence(j1, ev),
                    Err(RuntimeError::WorkerSessionMismatch { .. })
                ));
                assert!(matches!(
                    c.retry_job(j1, EventId::try_new(1, 1).ok()?),
                    Err(RuntimeError::WorkerSessionMismatch { .. })
                ));
                assert!(matches!(
                    c.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::WorkerSessionMismatch { .. })
                ));
                assert!(matches!(c.tick(), Err(RuntimeError::WorkerSessionMismatch { .. })));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_recover_with_context_sink_covers_replay_sink_binding_and_retry_paths() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
                let mut c = make_flex(1)?;
                c.worker_mut().track_owned = true;
                drop(
                    c.start_session(
                        SessionId::const_new::<214>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let mut other = make_flex(1)?;
                drop(
                    other
                        .start_session(SessionId::const_new::<215>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                let foreign_worker = other.worker().clone();
                let owned_worker = c.worker().clone();
                let store_snap = c.store().clone();
                let ctx_snap = c.contexts().clone();

                assert!(
                    FlexCoord::verify_worker_binding(&store_snap, &ctx_snap, &owned_worker).is_ok()
                );
                let mut fail_load_store = store_snap.clone();
                fail_load_store.fail_load = true;
                assert!(
                    FlexCoord::verify_worker_binding(&fail_load_store, &ctx_snap, &owned_worker)
                        .is_err()
                );
                let try_rec = |st, w, sink| {
                    FlexCoord::try_recover_with_context_sink(
                        st,
                        InMemoryPatternCatalog::new(),
                        w,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ctx_snap.clone(),
                        sink,
                    )
                    .ok()
                };
                assert!(
                    try_rec(fail_load_store, FlexWorker::default(), FlexContextSink::default())
                        .is_none()
                );
                let mut fail_sink = FlexContextSink::default();
                fail_sink.ensure_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                assert!(try_rec(store_snap.clone(), FlexWorker::default(), fail_sink).is_none());
                assert!(
                    try_rec(store_snap.clone(), foreign_worker, FlexContextSink::default())
                        .is_none()
                );

                let mut rec =
                    try_rec(store_snap, FlexWorker::default(), FlexContextSink::default())?;
                drop(rec.mark_in_doubt(j1).ok()?);
                let ev_acc = rec.record_retry_evidence(j1, ev).ok()?;
                drop(rec.retry_job(j1, ev_acc.id()).ok()?);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_tick_splice_composite_exit_ownership_loss_and_cancel_observed_paths() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let leaf = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
                let comp_wf = composite_step(leaf.clone()).ok()?;
                let root_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let (j1, j2) = (JobId::const_new::<1>(), JobId::const_new::<2>());

                // 1. Inline splice (AdmitSplice), EnterComposite, ExitComposite, and missing PatternRef.
                let mut c = make_flex(1)?;
                c.worker_mut().track_owned = true;
                drop(
                    c.start_session(
                        SessionId::const_new::<216>(),
                        root_wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                c.worker_mut().reports.extend([
                    (WorkerReport::Started { job: j1 }, None),
                    (
                        WorkerReport::Succeeded {
                            job: j1,
                            outcome: tag,
                            context_delta: Vec::new(),
                            expansion: Some(ExpansionProposal::Inline(comp_wf)),
                        },
                        None,
                    ),
                ]);
                // Started, Succeeded, AdmitSplice, EnterComposite, CreateJob(j2), SubmitJob(j2).
                for _ in 0..6 {
                    assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                // Lose ownership on j2 via worker_mut, then observe cancel on j2, then complete j2 -> ExitComposite.
                c.worker_mut().owned.clear();
                // Duplicate retained unresolved report (exact same report+seq already in pending_reports).
                let dup_rep = WorkerReport::Started { job: j2 };
                c.worker_mut()
                    .reports
                    .push_back((dup_rep.clone(), Some(crate::JobReportSeq::INITIAL)));
                c.store_mut().accept_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
                // DuplicateEvent with a different EventId does NOT clear pending.event_id.
                c.store_mut()
                    .accept_errs
                    .push_back(StoreError::DuplicateEvent(EventId::try_new(9, 999).ok()?));
                assert!(matches!(
                    c.tick(),
                    Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))
                ));
                // Re-trigger sync_worker_after_mut with same unacked (report, seq) already queued -> skips dup push.
                let _ = c.worker_mut();
                c.store_mut().accept_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
                // Also test acknowledge_pending_report with matching report but DIFFERENT seq!
                c.worker_mut().unacked =
                    Some((dup_rep, Some(crate::JobReportSeq::const_new::<9>())));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                c.worker_mut().unacked = None;
                // Complete j2 -> ExitComposite -> Completed!
                c.worker_mut().reports.push_back((
                    WorkerReport::Succeeded {
                        job: j2,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: None,
                    },
                    None,
                ));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Completed));

                // 2. Missing PatternRef -> ValidationRejected, CancelObserved sync, and Idle capped-drop limit.
                let mut c2 = make_flex(1)?;
                drop(
                    c2.start_session(SessionId::const_new::<217>(), root_wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                c2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let cancel_event = c2.request_cancel(j1).ok()?.id();
                c2.worker_mut()
                    .reports
                    .push_back((WorkerReport::CancelAcknowledged { job: j1, cancel_event }, None));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let _ = c2.worker_mut();
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_direct_command_guards_recover_unacked_and_missing_pattern_ref() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<3>());

                // 1. Missing PatternRef translation + pending-report guard on all direct commands + resolve_in_doubt_cancelled.
                let mut c = make_flex(1)?;
                drop(
                    c.start_session(
                        SessionId::const_new::<218>(),
                        wf.clone(),
                        Context::empty(),
                        tag,
                    )
                    .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                c.worker_mut().unacked = Some((WorkerReport::Started { job: j1 }, None));
                assert_eq!(c.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
                assert_eq!(
                    c.record_retry_evidence(j1, ev),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(
                    c.retry_job(j1, EventId::try_new(1, 1).ok()?),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                assert_eq!(
                    c.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::PendingWorkerReport(j1))
                );
                c.worker_mut().unacked = None;
                c.store_mut().accept_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                assert!(matches!(c.mark_in_doubt(j1), Err(RuntimeError::Store(_))));
                assert!(matches!(
                    c.resolve_in_doubt_cancelled(JobId::const_new::<99>()),
                    Err(RuntimeError::Kernel(KernelError::UnknownJob(_)))
                ));
                assert!(matches!(
                    c.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition { .. }))
                ));
                drop(c.mark_in_doubt(j1).ok()?);
                assert!(matches!(
                    c.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::Kernel(KernelError::CancelNotRequested(_)))
                ));
                // Fresh coordinator for cancel-requested -> InDoubt -> resolve_in_doubt_cancelled (Err then Ok).
                let mut c_cancel = make_flex(1)?;
                drop(
                    c_cancel
                        .start_session(SessionId::const_new::<220>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c_cancel.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                drop(c_cancel.request_cancel(j1).ok()?);
                drop(c_cancel.mark_in_doubt(j1).ok()?);
                c_cancel.store_mut().accept_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                assert!(matches!(
                    c_cancel.resolve_in_doubt_cancelled(j1),
                    Err(RuntimeError::Store(_))
                ));
                assert!(c_cancel.resolve_in_doubt_cancelled(j1).is_ok());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn flex_recover_with_unacked_report_and_missing_pattern_ref_cover_edge_paths() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let j1 = JobId::const_new::<1>();
                let mut c2 = make_flex(1)?;
                drop(
                    c2.start_session(SessionId::const_new::<219>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                for _ in 0..2 {
                    assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                }
                let mut rec_w = c2.worker().clone();
                rec_w.unacked =
                    Some((WorkerReport::Started { job: j1 }, Some(crate::JobReportSeq::INITIAL)));
                let rec_ok = FlexCoord::try_recover_with_context_sink(
                    c2.store().clone(),
                    InMemoryPatternCatalog::new(),
                    rec_w.clone(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    c2.contexts().clone(),
                    FlexContextSink::default(),
                );
                assert!(rec_ok.is_ok());
                // Now commit Started(j1, seq=1), then verify a stored-cursor repeat succeeds
                // without rewriting the cursor, while an unpersisted capped sequenced drop hits
                // `persist_job_report_cursor` and returns Err.
                c2.worker_mut().reports.push_back((
                    WorkerReport::Started { job: j1 },
                    Some(crate::JobReportSeq::INITIAL),
                ));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                let mut cur_err_store = c2.store().clone();
                cur_err_store.cursor_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                let recover_flex = |store: FlexStore, w: FlexWorker, ctx: ContextStore<String>| {
                    FlexCoord::try_recover_with_context_sink(
                        store,
                        InMemoryPatternCatalog::new(),
                        w,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                        ctx,
                        FlexContextSink::default(),
                    )
                    .ok()
                };
                assert!(recover_flex(cur_err_store, rec_w, c2.contexts().clone()).is_some());
                let mut cap_coord =
                    recover_flex(c2.store().clone(), c2.worker().clone(), c2.contexts().clone())?;
                assert!(cap_coord.request_cancel(j1).is_ok());
                assert!(cap_coord.mark_in_doubt(j1).is_ok());
                let mut cap_store = cap_coord.store().clone();
                cap_store.cursor_errs.push_back(StoreError::Io {
                    op: crate::StoreIoOp::WriteFile,
                    kind: crate::StoreIoErrorKind::Interrupted,
                });
                let mut cap_w = cap_coord.worker().clone();
                cap_w.unacked = Some((
                    WorkerReport::RetryEvidence {
                        job: j1,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::const_new::<1>(),
                        ),
                    },
                    Some(crate::JobReportSeq::const_new::<2>()),
                ));
                assert!(recover_flex(cap_store, cap_w, cap_coord.contexts().clone()).is_none());
                let missing_pid = PatternId::try_new("missing-flex".to_owned()).ok()?;
                c2.worker_mut().reports.push_back((
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: Vec::new(),
                        expansion: Some(ExpansionProposal::PatternRef {
                            id: missing_pid,
                            version: None,
                        }),
                    },
                    None,
                ));
                assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod steering_state {
        use super::*;
        use crate::CoordinatorSteeringState;

        #[test]
        fn defaults_to_running_and_reflects_durable_pause_resume_transitions() {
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
                assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
                assert!(matches!(
                    coord.pause_admissions(),
                    Err(RuntimeError::Refused {
                        refusal: symbiote_event_log::Refusal::DomainRejected(
                            KernelError::SessionNotStarted
                        ),
                        ..
                    })
                ));
                drop(
                    coord
                        .start_session(SessionId::const_new::<500>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert!(matches!(
                    coord.pause_admissions().ok()?.payload(),
                    Fact::AdmissionsPaused { .. }
                ));
                assert_eq!(coord.steering_state(), CoordinatorSteeringState::Paused);
                assert!(matches!(
                    coord.resume_admissions().ok()?.payload(),
                    Fact::AdmissionsResumed { .. }
                ));
                assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod pause_admissions {
        use super::*;
        use crate::CoordinatorSteeringState;

        #[test]
        fn pauses_job_submission_while_draining_in_flight_reports_and_survives_recovery() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<501>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                drop(coord.pause_admissions().ok()?);
                assert_eq!(coord.steering_state(), CoordinatorSteeringState::Paused);
                // Materialize atomic transition -> JobCreated.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                // Submission is withheld while paused.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(coord.worker().dispatched.len(), 0);

                // Recover from the persisted store and verify Paused state survives restart.
                let store = coord.store().clone();
                let contexts = coord.contexts().clone();
                let mut recovered = Coordinator::recover(
                    store,
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    contexts,
                )
                .ok()?;
                assert_eq!(recovered.steering_state(), CoordinatorSteeringState::Paused);
                assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(recovered.worker().dispatched.len(), 0);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod resume_admissions {
        use super::*;
        use crate::{CoordinatorSteeringState, SteeringGuidance};

        #[test]
        fn resumes_submission_and_delivers_pending_guidance() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<502>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                drop(coord.pause_admissions().ok()?);
                let g1 = SteeringGuidance::try_new("stay focused".to_owned()).ok()?;
                drop(coord.inject_guidance(g1).ok()?);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
                assert_eq!(coord.pending_guidance().len(), 1);

                drop(coord.resume_admissions().ok()?);
                assert_eq!(coord.steering_state(), CoordinatorSteeringState::Running);
                // Guidance is durably consumed on JobSubmitted and delivered to worker.
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.pending_guidance(), []);
                assert_eq!(coord.worker().dispatched.len(), 1);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod inject_guidance {
        use std::cell::RefCell;

        use super::*;
        use crate::{MAX_PENDING_STEERING_GUIDANCE, SteeringError, SteeringGuidance};

        /// Records the guidance passed to provenance lookup and steered dispatch.
        #[derive(Default)]
        struct GuidanceWorker {
            recorded: RefCell<Vec<Vec<SteeringGuidance>>>,
            delivered: Vec<Vec<SteeringGuidance>>,
        }

        impl WorkerPort<String> for GuidanceWorker {
            fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
                Err(WorkerError::DispatchRejected("guidance was left out".to_owned()))
            }

            fn dispatch_with_guidance(
                &mut self,
                _job: DispatchedJob<String>,
                guidance: &[SteeringGuidance],
            ) -> Result<(), WorkerError> {
                self.delivered.push(guidance.to_vec());
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

            fn producer_provenance(
                &self,
                _job: &DispatchedJob<String>,
            ) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn steered_producer_provenance(
                &self,
                job: &DispatchedJob<String>,
                guidance: &[SteeringGuidance],
            ) -> crate::ProducerProvenance {
                self.recorded.borrow_mut().push(guidance.to_vec());
                self.producer_provenance(job)
            }

            fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                None
            }

            impl_unit_stateless_worker_tail!(String);
        }

        fn check_guidance_of_one_job(guidance: &[SteeringGuidance]) {
            let mut coord = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                crate::OrderedWorkerPort::new(GuidanceWorker::default()),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::<String>::new(),
            );
            let workflow = sequence(vec![CapabilityId::const_new::<1>()]).expect("workflow");
            let tag = GuardTag::const_new::<1>();
            drop(
                coord
                    .start_session(SessionId::const_new::<1>(), workflow, Context::empty(), tag)
                    .expect("start"),
            );
            for item in guidance {
                assert!(coord.inject_guidance(item.clone()).is_ok());
            }

            for _ in 0..2 {
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }

            let worker = coord.worker().inner();
            assert_eq!(*worker.recorded.borrow(), [guidance]);
            assert_eq!(worker.delivered, [guidance]);
        }

        #[test]
        fn asks_for_provenance_and_dispatches_with_the_queued_guidance() {
            let guidance = ["first", "second"]
                .map(|text| SteeringGuidance::try_new(text.to_owned()).expect("guidance"));
            check_guidance_of_one_job(&guidance);
        }

        #[test]
        fn dispatches_without_guidance_through_the_same_steered_path() {
            check_guidance_of_one_job(&[]);
        }

        #[test]
        fn enforces_queue_limit_and_persists_guidance_consumption_on_submit() {
            let checked = (|| -> Option<()> {
                let tag = GuardTag::const_new::<1>();
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let worker = MockWorker {
                    reject_dispatch: Some("worker busy".to_owned()),
                    ..MockWorker::default()
                };
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<503>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                drop(coord.pause_admissions().ok()?);
                for idx in 0..MAX_PENDING_STEERING_GUIDANCE {
                    let item = SteeringGuidance::try_new(format!("g-{idx}")).ok()?;
                    drop(coord.inject_guidance(item).ok()?);
                    assert_eq!(coord.pending_guidance().len(), idx + 1);
                }
                let overflow = SteeringGuidance::try_new("overflow".to_owned()).ok()?;
                let err = coord.inject_guidance(overflow);
                assert_eq!(
                    err,
                    Err(RuntimeError::Steering(SteeringError::QueueFull {
                        max: MAX_PENDING_STEERING_GUIDANCE,
                    }))
                );
                assert!(err.err().is_some_and(|e| {
                    e.to_string().contains(&MAX_PENDING_STEERING_GUIDANCE.to_string())
                }));
                // Resume and attempt dispatch: JobSubmitted durably consumes queued guidance before dispatch.
                drop(coord.resume_admissions().ok()?);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // JobCreated
                assert!(matches!(coord.tick(), Err(RuntimeError::Worker(_))));
                assert_eq!(coord.pending_guidance(), []);
                assert_eq!(
                    coord.view().job_consumed_guidance(JobId::const_new::<1>()).len(),
                    MAX_PENDING_STEERING_GUIDANCE
                );
                let while_pending_cleanup = SteeringGuidance::try_new("blocked".to_owned()).ok()?;
                assert!(matches!(
                    coord.inject_guidance(while_pending_cleanup),
                    Err(RuntimeError::PendingDispatchFailure(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod pending_guidance {
        use super::*;
        use crate::SteeringGuidance;

        #[test]
        fn returns_buffered_guidance_in_fifo_order_across_with_artifact_store_and_recovery() {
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<504>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                let g1 = SteeringGuidance::try_new("first".to_owned()).ok()?;
                let g2 = SteeringGuidance::try_new("second".to_owned()).ok()?;
                drop(coord.inject_guidance(g1.clone()).ok()?);
                drop(coord.inject_guidance(g2.clone()).ok()?);
                let coord = coord.with_artifact_store(crate::InMemoryArtifactStore::new());
                assert_eq!(coord.pending_guidance(), &[g1.clone(), g2.clone()]);

                let recovered = Coordinator::recover(
                    coord.store().clone(),
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    MockWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    coord.contexts().clone(),
                )
                .ok()?;
                assert_eq!(recovered.pending_guidance(), &[g1, g2]);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod refusal_storage_limits {
        use symbiote_event_log::{Accepted, DiagnosticTimestamp};
        use symbiote_kernel::ExecutionView;

        use super::*;
        use crate::domain::{JobReportCursor, JobReportSeq, StoreCapacityResource};
        use crate::event_store::{
            AcceptedReportMetadata, EventLogSnapshot, EventLogStore, StoreError,
        };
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

            fn next_scope_id(
                &mut self,
            ) -> Result<symbiote_kernel::ScopeInstanceId, crate::EnvError> {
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
            use super::super::super::persisted::{
                PersistErrorOrigin, refusal_persist_error_origin,
            };

            let full_err = StoreError::CapacityExceeded {
                resource: StoreCapacityResource::RejectedEvents,
                limit: 16,
            };
            let other_err = StoreError::LockHeld;
            let domain_ref =
                symbiote_event_log::Refusal::DomainRejected(KernelError::SessionNotStarted);
            let cap_ref: symbiote_event_log::Refusal<KernelError> =
                symbiote_event_log::Refusal::CapacityExceeded;

            assert_eq!(
                refusal_persist_error_origin(&other_err, &domain_ref),
                PersistErrorOrigin::Other
            );
            assert_eq!(
                refusal_persist_error_origin(&full_err, &cap_ref),
                PersistErrorOrigin::Other
            );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<801>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);

                let j1 = JobId::const_new::<1>();
                let mut seq = 1u64;
                let mut push = |c: &mut Coordinator<
                    _,
                    _,
                    _,
                    OrderedWorkerPort<DurableMockWorker, String>,
                    _,
                    _,
                >,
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
                assert_eq!(
                    coord.max_stored_refusals_of_job(),
                    MAX_STORED_REFUSALS_PER_JOB as usize
                );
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
                assert!(
                    matches!(started, TickOutcome::Progressed(acc) if acc.id() == expected_recycled)
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<802>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<803>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                assert_eq!(
                    swapped.poll_durable_report(),
                    Some(WorkerReport::Reconciled { job: j1 })
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<804>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<805>(), wf, Context::empty(), tag)
                        .ok()?,
                );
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
                drop(
                    coord
                        .start_session(SessionId::const_new::<806>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                drop(coord.tick().ok()?);
                drop(coord.tick().ok()?);
                let j1 = JobId::const_new::<1>();

                // 1) Unsequenced held InDoubt while pending_reports holds both a sequenced report
                //    and a different unsequenced report for j1.
                coord.pending_reports.push_back(super::super::super::PendingWorkerReport::new(
                    WorkerReport::Started { job: j1 },
                    Some(JobReportSeq::const_new::<1>()),
                    false,
                ));
                coord.pending_reports.push_back(super::super::super::PendingWorkerReport::new(
                    WorkerReport::Reconciled { job: j1 },
                    None,
                    false,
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
                let mut push_seq =
                    |w: &mut OrderedWorkerPort<DurableMockWorker, String>,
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
                    false,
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
                assert_eq!(
                    coord.store().job_report_cursor(j1),
                    Some(JobReportCursor::Next(after_seq))
                );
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

            fn next_scope_id(
                &mut self,
            ) -> Result<symbiote_kernel::ScopeInstanceId, crate::EnvError> {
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
                let started =
                    coord.start_session(SessionId::const_new::<807>(), wf, init, tag).ok()?;

                coord.env.fail_scope = true;
                assert_eq!(coord.tick(), Err(RuntimeError::Env(crate::EnvError::ScopeIdExhausted)));

                coord.env.fail_coord_event = true;
                assert_eq!(
                    coord.tick(),
                    Err(RuntimeError::Env(crate::EnvError::EventSeqExhausted(
                        crate::COORDINATOR_PRODUCER
                    )))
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
    }
}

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

mod multi_session_coordinator {
    use core::num::NonZeroU64;

    use symbiote_context::Context;
    use symbiote_kernel::{
        CoordinatorSteeringState, JobPhase, SessionId, SessionRunSalt, SessionStatus,
        SteeringGuidance,
    };

    use super::*;

    #[test]
    fn drives_concurrent_sessions_with_per_session_controls_and_drains_cancelled_jobs() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let s1 = SessionId::const_new::<1>();
            let s2 = SessionId::const_new::<2>();
            let s3 = SessionId::const_new::<3>();
            let salt = SessionRunSalt::try_new(NonZeroU64::new(77)?).ok()?;

            let mut coord = make_coordinator(2);
            drop(
                coord
                    .start_session_with_salt(
                        s1,
                        wf.clone(),
                        Context::try_new(vec!["s1".to_owned()]).ok()?,
                        tag,
                        Some(salt),
                    )
                    .ok()?,
            );
            drop(
                coord
                    .start_session(
                        s2,
                        wf.clone(),
                        Context::try_new(vec!["s2".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            drop(
                coord
                    .start_session(s3, wf, Context::try_new(vec!["s3".to_owned()]).ok()?, tag)
                    .ok()?,
            );

            // Pause s2 with guidance; cancel s3; s1 still advances!
            let note = SteeringGuidance::try_new("s2-guidance".to_owned()).ok()?;
            drop(coord.pause_session_admissions(s2).ok()?);
            assert_eq!(coord.session_steering_state(s2), Some(CoordinatorSteeringState::Paused));
            drop(coord.inject_session_guidance(s2, note.clone()).ok()?);
            assert_eq!(coord.session_pending_guidance(s2), std::slice::from_ref(&note));
            assert_eq!(coord.session_pending_guidance(SessionId::const_new::<99>()), &[]);
            assert_eq!(coord.session_steering_state(SessionId::const_new::<99>()), None);

            // Materialize all three Created jobs.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // Cancel s3 -> next tick drains s3's Created job as Failed(Cancelled).
            drop(coord.cancel_session(s3).ok()?);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let s3_job = JobId::const_new::<3>();
            assert_eq!(
                coord.view().job(s3_job).map(symbiote_kernel::JobRecord::phase),
                Some(JobPhase::Cancelled)
            );

            // Next tick submits s1's job (skipping paused s2), then s1 succeeds.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j1 = JobId::const_new::<1>();
            assert_eq!(coord.view().job_consumed_guidance(j1), &[]);
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["s1-done".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

            // Update s1's head context monotonically and complete s1.
            let next_ctx =
                Context::try_new(vec!["s1".to_owned(), "s1-done".to_owned(), "s1-head".to_owned()])
                    .ok()?;
            drop(coord.update_session_context(s1, next_ctx).ok()?);
            drop(coord.complete_session(s1).ok()?);
            assert_eq!(coord.view().session(s1).map(|r| r.status), Some(SessionStatus::Completed));

            // Resume s2: delivers guidance to s2's job and completes s2.
            drop(coord.resume_session_admissions(s2).ok()?);
            assert_eq!(coord.session_steering_state(s2), Some(CoordinatorSteeringState::Running));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j2 = JobId::const_new::<2>();
            assert_eq!(coord.view().job_consumed_guidance(j2), &[note]);
            assert_eq!(coord.session_pending_guidance(s2), &[]);
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: vec!["s2-done".to_owned()],
                expansion: None,
            });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            drop(coord.complete_session(s2).ok()?);

            // Recovery preserves all three session states and reverse context ownership.
            let recovered = Coordinator::recover(
                coord.store().clone(),
                InMemoryPatternCatalog::new(),
                MockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                coord.contexts().clone(),
            )
            .ok()?;
            assert_eq!(recovered.view().sessions(), coord.view().sessions());
            assert_eq!(recovered.view().context_owners(), coord.view().context_owners());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn enforces_per_session_guidance_queue_capacity_and_drains_running_cancelled_session_jobs() {
        let checked = (|| -> Option<()> {
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
            let tag = GuardTag::const_new::<1>();
            let s1 = SessionId::const_new::<1>();
            let s2 = SessionId::const_new::<2>();
            let mut coord = make_coordinator(2);
            drop(
                coord
                    .start_session(
                        s1,
                        wf.clone(),
                        Context::try_new(vec!["s1".to_owned()]).ok()?,
                        tag,
                    )
                    .ok()?,
            );
            drop(
                coord
                    .start_session(s2, wf, Context::try_new(vec!["s2".to_owned()]).ok()?, tag)
                    .ok()?,
            );

            // Fill s1's steering guidance queue to MAX_PENDING_STEERING_GUIDANCE (64).
            for idx in 0..symbiote_kernel::MAX_PENDING_STEERING_GUIDANCE {
                let g = SteeringGuidance::try_new(format!("g-{idx}")).ok()?;
                drop(coord.inject_session_guidance(s1, g).ok()?);
            }
            let overflow = SteeringGuidance::try_new("overflow".to_owned()).ok()?;
            assert_eq!(
                coord.inject_session_guidance(s1, overflow),
                Err(RuntimeError::Steering(crate::SteeringError::QueueFull {
                    max: symbiote_kernel::MAX_PENDING_STEERING_GUIDANCE,
                }))
            );

            // Create and submit jobs for s1 and s2, then cancel s1 while its job is Running.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            let j1 = JobId::const_new::<1>();
            coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            drop(coord.cancel_session(s1).ok()?);

            // First tick after cancel issues RequestCancel + worker.send_cancel for Running j1.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert!(coord.view().job(j1).is_some_and(JobRecord::is_cancel_requested));
            assert_eq!(coord.worker().cancelled, vec![j1]);

            // Subsequent tick does not duplicate RequestCancel once cancel is already requested.
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
            assert_eq!(coord.worker().cancelled, vec![j1]);

            // Cancelling s2 while its job j2 is still Submitted also triggers RequestCancel + send_cancel.
            let j2 = JobId::const_new::<2>();
            drop(coord.cancel_session(s2).ok()?);
            assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert!(coord.view().job(j2).is_some_and(JobRecord::is_cancel_requested));
            assert_eq!(coord.worker().cancelled, vec![j1, j2]);
            assert_eq!(
                serde_json::from_str::<SessionStatus>(r#""active""#).ok(),
                Some(SessionStatus::Active)
            );
            assert!(serde_json::from_str::<SessionStatus>(r#""unknown""#).is_err());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
