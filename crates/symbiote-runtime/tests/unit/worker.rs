use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_event_log::EventId;
use symbiote_kernel::{
    CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID, RetrySafetyEvidence, RetryWitnessId,
};
use symbiote_petri::{GuardTag, TransitionId};

use super::{
    CancelSignal, DispatchedJob, ExpansionProposal, JobDeadlineTarget, SequencedWorkerReport,
    WorkerError, WorkerPort, WorkerReport, retention_state_from_unacknowledged,
    verify_worker_session_binding, verify_worker_session_context_match,
};
use crate::domain::{
    JobReportCursor, JobReportSeq, SessionBinding, WorkerJobOwnership, WorkerRetentionState,
    WorkerSessionError,
};

mod expansion_proposal {
    use super::*;

    mod resolve {
        use super::*;

        #[test]
        fn resolves_inline_exact_version_and_latest_from_catalog() {
            let mut catalog = InMemoryPatternCatalog::new();
            let wf_v1 = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let wf_v2 =
                sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok();
            let id = PatternId::try_new("core/expand".to_owned()).ok();
            let missing_id = PatternId::try_new("core/missing".to_owned()).ok();

            let checked =
                wf_v1.zip(wf_v2).zip(id.zip(missing_id)).map(|((w1, w2), (pid, missing))| {
                    let p1 =
                        Pattern::new(pid.clone(), PatternVersion::const_new::<1>(), w1.clone());
                    let p2 =
                        Pattern::new(pid.clone(), PatternVersion::const_new::<2>(), w2.clone());
                    assert_eq!(catalog.register(p1), Ok(()));
                    assert_eq!(catalog.register(p2), Ok(()));

                    let inline = ExpansionProposal::Inline(w1.clone());
                    assert_eq!(inline.resolve(&catalog), Some(w1.clone()));

                    let exact = ExpansionProposal::PatternRef {
                        id: pid.clone(),
                        version: Some(PatternVersion::const_new::<1>()),
                    };
                    assert_eq!(exact.resolve(&catalog), Some(w1));

                    let latest = ExpansionProposal::PatternRef { id: pid.clone(), version: None };
                    assert_eq!(latest.resolve(&catalog), Some(w2));

                    let absent_ver = ExpansionProposal::PatternRef {
                        id: pid,
                        version: Some(PatternVersion::const_new::<9>()),
                    };
                    assert_eq!(absent_ver.resolve(&catalog), None);

                    let absent_id = ExpansionProposal::PatternRef { id: missing, version: None };
                    assert_eq!(absent_id.resolve(&catalog), None);
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod resolve_with_pattern {
        use super::*;

        #[test]
        fn returns_resolved_pattern_id_and_version_for_pattern_ref_and_none_for_inline() {
            let mut catalog = InMemoryPatternCatalog::new();
            let checked = (|| -> Option<()> {
                let w1 = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
                let w2 =
                    sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()])
                        .ok()?;
                let pid = PatternId::try_new("core/expand".to_owned()).ok()?;
                let v1 = PatternVersion::const_new::<1>();
                let v2 = PatternVersion::const_new::<2>();
                assert_eq!(catalog.register(Pattern::new(pid.clone(), v1, w1.clone())), Ok(()));
                assert_eq!(catalog.register(Pattern::new(pid.clone(), v2, w2.clone())), Ok(()));

                assert_eq!(
                    ExpansionProposal::Inline(w1.clone()).resolve_with_pattern(&catalog),
                    Some((w1.clone(), None))
                );
                assert_eq!(
                    ExpansionProposal::PatternRef { id: pid.clone(), version: Some(v1) }
                        .resolve_with_pattern(&catalog),
                    Some((w1, Some((pid.clone(), v1))))
                );
                assert_eq!(
                    ExpansionProposal::PatternRef { id: pid.clone(), version: None }
                        .resolve_with_pattern(&catalog),
                    Some((w2, Some((pid.clone(), v2))))
                );
                assert_eq!(
                    ExpansionProposal::PatternRef {
                        id: pid,
                        version: Some(PatternVersion::const_new::<9>()),
                    }
                    .resolve_with_pattern(&catalog),
                    None
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod worker_error {
    use super::*;

    #[test]
    fn displays_dispatch_rejection_reason() {
        let err = WorkerError::DispatchRejected("queue full".to_owned());
        assert!(err.to_string().contains("queue full"));
    }
}

mod worker_report {
    use super::*;

    mod job_id {
        use symbiote_event_log::EventId;

        use super::*;

        #[test]
        fn returns_target_job_id_for_every_variant() {
            let checked = EventId::try_new(1, 9).ok().map(|cancel_event| {
                let job = JobId::const_new::<42>();
                let reports = [
                    WorkerReport::<u8>::Started { job },
                    WorkerReport::InDoubt { job },
                    WorkerReport::Reconciled { job },
                    WorkerReport::RetryEvidence {
                        job,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::const_new::<7>(),
                        ),
                    },
                    WorkerReport::CancelAcknowledged { job, cancel_event },
                    WorkerReport::Succeeded {
                        job,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec![1],
                        expansion: None,
                    },
                    WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                    WorkerReport::LateNotification { job, detail: "late".to_owned() },
                ];
                for report in &reports {
                    assert_eq!(report.job_id(), job);
                }
            });
            assert_eq!(checked, Some(()));
        }
    }
}

mod worker_messages {
    use symbiote_kernel::EpochMillis;

    use super::*;

    #[test]
    fn constructs_dispatched_job_and_all_report_variants() {
        let checked =
            EventId::try_new(1, 2).ok().map(|cancel_event| {
                let job = JobId::const_new::<1>();
                let dispatched = DispatchedJob {
                    job_id: job,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<1>(),
                        Context::<u8>::empty(),
                    ),
                    deadline_epoch_ms: Some(EpochMillis::from_millis(5_000)),
                };
                assert_eq!(dispatched.job_id, job);
                assert_eq!(dispatched.deadline_epoch_ms, Some(EpochMillis::from_millis(5_000)));

                let reports = [
                    WorkerReport::<u8>::Started { job },
                    WorkerReport::InDoubt { job },
                    WorkerReport::Reconciled { job },
                    WorkerReport::RetryEvidence {
                        job,
                        evidence: RetrySafetyEvidence::typed_semantics(
                            RetryWitnessId::const_new::<7>(),
                        ),
                    },
                    WorkerReport::CancelAcknowledged { job, cancel_event },
                    WorkerReport::Succeeded {
                        job,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec![42],
                        expansion: None,
                    },
                    WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                    WorkerReport::LateNotification { job, detail: "late".to_owned() },
                ];
                assert_eq!(reports.len(), 8);
                let terminal_flags: Vec<bool> =
                    reports.iter().map(WorkerReport::is_terminal).collect();
                assert_eq!(
                    terminal_flags,
                    vec![false, false, false, false, false, true, true, false]
                );
            });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn wire_messages_deny_unknown_fields() {
        assert!(
            serde_json::from_str::<ExpansionProposal>(
                r#"{"PatternRef":{"id":"core/expand","versoin":1}}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<DispatchedJob<u8>>(
                r#"{"job_id":1,"scope":1,"transition":1,"input":{"capability":1,"context":[]},"extra":true}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<WorkerReport<u8>>(
                r#"{"Succeeded":{"job":1,"outcome":1,"context_delta":[],"expansoin":null}}"#
            )
            .is_err()
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn dispatched_job_defaults_missing_deadline_epoch_ms_to_none() {
        let decoded: Result<DispatchedJob<u8>, _> = serde_json::from_str(
            r#"{"job_id":1,"scope":1,"transition":1,"input":{"capability":1,"context":[]}}"#,
        );
        assert!(matches!(decoded, Ok(job) if job.deadline_epoch_ms.is_none()));
    }
}

mod cancel_signal {
    use super::*;

    mod cancel_event {
        use super::*;

        #[test]
        fn returns_event_id_for_requested_and_none_for_fence_retired() {
            let checked = EventId::try_new(1, 7).ok().map(|ev| {
                let requested = CancelSignal::Requested(ev);
                let fence = CancelSignal::FenceRetired;
                assert_eq!(requested.cancel_event(), Some(ev));
                assert_eq!(fence.cancel_event(), None);
                #[cfg(feature = "serde")]
                {
                    let req_json = serde_json::to_string(&requested).ok();
                    assert_eq!(
                        req_json
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<CancelSignal>(s).ok()),
                        Some(requested)
                    );
                    let fence_json = serde_json::to_string(&fence).ok();
                    assert_eq!(
                        fence_json
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<CancelSignal>(s).ok()),
                        Some(fence)
                    );
                    assert!(serde_json::from_str::<CancelSignal>(r#""Unknown""#).is_err());
                    assert!(serde_json::from_str::<CancelSignal>("123").is_err());
                    assert!(
                        serde_json::from_str::<CancelSignal>(
                            r#"{"Requested":{"producer":1,"seq":7,"extra":true}}"#
                        )
                        .is_err()
                    );
                }
            });
            assert_eq!(checked, Some(()));
        }
    }
}

mod worker_port {
    use std::collections::VecDeque;

    use super::*;

    #[derive(Default)]
    struct MinimalWorker {
        reports: VecDeque<WorkerReport<u8>>,
    }

    impl WorkerPort<u8> for MinimalWorker {
        fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
            Ok(())
        }

        fn send_cancel(&mut self, _job: JobId, _signal: CancelSignal) {}

        fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
            self.reports.pop_front()
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<u8>> {
            self.poll_report()
        }

        fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<u8>> {
            None
        }

        fn acknowledge_report(&mut self, _job: JobId) {}

        fn unacknowledged_report(&self) -> Option<WorkerReport<u8>> {
            None
        }

        fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
            None
        }

        fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
            WorkerJobOwnership::Unknown
        }

        fn next_job_deadline(
            &self,
            _target: JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn producer_provenance(&self, _job: &DispatchedJob<u8>) -> crate::ProducerProvenance {
            crate::ProducerProvenance::Synthetic
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn session_binding(&self) -> Option<SessionBinding> {
            None
        }

        fn retention_state(&self) -> WorkerRetentionState {
            retention_state_from_unacknowledged(self.unacknowledged_report().is_some())
        }

        fn verify_session_binding(
            &self,
            expected: SessionBinding,
        ) -> Result<(), WorkerSessionError> {
            verify_worker_session_binding(self.session_binding(), self.retention_state(), expected)
        }

        fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&Context<u8>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<u8>,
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
            initial_context: &Context<u8>,
        ) -> Result<(), WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }

        fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}

        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[crate::SteeringGuidance],
        ) {
        }
    }

    #[test]
    fn explicit_stateless_worker_methods_report_unknown_ownership_and_clean_retention() {
        let job = JobId::const_new::<5>();
        let mut worker = MinimalWorker::default();
        worker.reports.push_back(WorkerReport::Started { job });

        assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
        assert_eq!(worker.current_epoch_millis(), None);
        assert_eq!(worker.unacknowledged_report(), None);
        assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
        assert_eq!(worker.session_binding(), None);
        let binding = SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<1>(),
            crate::domain::SessionOriginDigest::from_bytes(b"default-worker"),
        );
        assert_eq!(worker.bind_session(binding), Ok(()));
        assert_eq!(worker.session_binding(), None);
        assert_eq!(worker.poll_durable_report(), Some(WorkerReport::Started { job }));
        assert_eq!(worker.poll_sequenced_report(), None);
        worker.acknowledge_report(job);
        assert_eq!(worker.poll_durable_report(), None);
        assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
    }

    #[test]
    fn retention_state_from_unacknowledged_classifies_clean_and_retaining() {
        assert_eq!(retention_state_from_unacknowledged(false), WorkerRetentionState::Clean);
        assert_eq!(retention_state_from_unacknowledged(true), WorkerRetentionState::RetainingWork);
    }

    mod verify_worker_session_binding {
        use super::*;
        use crate::domain::{SessionOriginDigest, WorkerSessionError};

        #[test]
        fn classifies_clean_dirty_matching_and_foreign_bindings() {
            let binding = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"ctx-verify"),
            );
            let other = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<2>(),
                SessionOriginDigest::from_bytes(b"ctx-verify-other"),
            );
            assert_eq!(
                super::verify_worker_session_binding(None, WorkerRetentionState::Clean, binding),
                Ok(())
            );
            assert_eq!(
                super::verify_worker_session_binding(
                    None,
                    WorkerRetentionState::RetainingWork,
                    binding
                ),
                Err(WorkerSessionError::DirtyUnbound)
            );
            assert_eq!(
                super::verify_worker_session_binding(
                    Some(binding),
                    WorkerRetentionState::RetainingWork,
                    binding
                ),
                Ok(())
            );
            assert_eq!(
                super::verify_worker_session_binding(
                    Some(other),
                    WorkerRetentionState::Clean,
                    binding
                ),
                Err(WorkerSessionError::AlreadyBound(other))
            );
        }
    }

    mod verify_worker_session_context_match {
        use super::*;
        use crate::domain::{SessionOriginDigest, WorkerSessionError};

        #[test]
        fn rejects_context_mismatch_and_propagates_binding_errors() {
            let binding = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"ctx-match"),
            );
            let other = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<2>(),
                SessionOriginDigest::from_bytes(b"ctx-match-other"),
            );
            assert_eq!(
                super::verify_worker_session_context_match(Ok(()), Some(binding), true, binding),
                Ok(())
            );
            assert_eq!(
                super::verify_worker_session_context_match(Ok(()), Some(binding), false, binding),
                Err(WorkerSessionError::AlreadyBound(binding))
            );
            assert_eq!(
                super::verify_worker_session_context_match(Ok(()), None, false, binding),
                Err(WorkerSessionError::AlreadyBound(binding))
            );
            assert_eq!(
                super::verify_worker_session_context_match(
                    Err(WorkerSessionError::AlreadyBound(other)),
                    Some(other),
                    true,
                    binding
                ),
                Err(WorkerSessionError::AlreadyBound(other))
            );
        }
    }

    mod unacknowledged_report_seq {
        use super::*;

        #[test]
        fn returns_none_on_unsequenced_workers() {
            let worker = MinimalWorker::default();
            assert_eq!(worker.unacknowledged_report_seq(), None);
        }
    }

    mod restore_job_report_cursor {
        use super::*;

        #[test]
        fn accepts_cursor_on_unsequenced_workers() {
            let mut worker = MinimalWorker::default();
            worker.restore_job_report_cursor(
                JobId::const_new::<1>(),
                crate::domain::JobReportCursor::Exhausted,
            );
            assert_eq!(worker.unacknowledged_report_seq(), None);
        }
    }

    mod session_initial_context {
        use super::*;

        #[test]
        fn returns_none_on_minimal_worker() {
            let worker = MinimalWorker::default();
            assert_eq!(worker.session_initial_context(), None);
        }
    }

    mod verify_session_binding_with_context {
        use super::*;
        use crate::domain::SessionOriginDigest;

        #[test]
        fn delegates_through_explicit_context_match_helper() {
            let binding = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"ctx-verify"),
            );
            let ctx_a = Context::try_new(vec![1u8]).unwrap_or_else(|_| Context::empty());
            let mut worker = MinimalWorker::default();
            assert_eq!(worker.verify_session_binding_with_context(binding, &ctx_a), Ok(()));
            assert_eq!(worker.bind_session_with_context(binding, &ctx_a), Ok(()));
        }
    }
}

mod worker_session_context_slot {
    use super::*;
    use crate::WorkerSessionContextSlot;
    use crate::domain::{SessionOriginDigest, WorkerSessionError};

    fn sample_binding(tag: &[u8]) -> SessionBinding {
        SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<1>(),
            SessionOriginDigest::from_bytes(tag),
        )
    }

    mod new {
        use super::*;

        #[test]
        fn starts_unbound_matching_default() {
            let slot = WorkerSessionContextSlot::<u8>::new();
            assert_eq!(slot, WorkerSessionContextSlot::default());
            assert_eq!(slot.binding(), None);
            assert_eq!(slot.initial_context(), None);
        }
    }

    mod binding {
        use super::*;

        #[test]
        fn reflects_bound_session_binding() {
            let b = sample_binding(b"bind");
            let ctx = Context::try_new(vec![1u8]).unwrap_or_else(|_| Context::empty());
            let mut slot = WorkerSessionContextSlot::new();
            assert_eq!(slot.binding(), None);
            assert_eq!(
                slot.bind_or_verify_with_state(b, &ctx, WorkerRetentionState::Clean),
                Ok(())
            );
            assert_eq!(slot.binding(), Some(b));
        }
    }

    mod initial_context {
        use super::*;

        #[test]
        fn returns_exact_bound_initial_context() {
            let b = sample_binding(b"ctx");
            let ctx = Context::try_new(vec![9u8]).unwrap_or_else(|_| Context::empty());
            let mut slot = WorkerSessionContextSlot::new();
            assert_eq!(slot.initial_context(), None);
            assert_eq!(
                slot.bind_or_verify_with_state(b, &ctx, WorkerRetentionState::Clean),
                Ok(())
            );
            assert_eq!(slot.initial_context(), Some(&ctx));
        }
    }

    mod verify_with_state {
        use super::*;

        #[test]
        fn rejects_colliding_binding_with_distinct_initial_context_and_dirty_legacy_binding() {
            let b = sample_binding(b"same-digest");
            let b_other = sample_binding(b"other-digest");
            let ctx_a = Context::try_new(vec![1u8]).unwrap_or_else(|_| Context::empty());
            let ctx_b = Context::try_new(vec![2u8]).unwrap_or_else(|_| Context::empty());
            let mut slot = WorkerSessionContextSlot::new();
            assert_eq!(
                slot.verify_with_state(b, &ctx_a, WorkerRetentionState::RetainingWork),
                Err(WorkerSessionError::DirtyUnbound)
            );
            assert_eq!(
                slot.bind_or_verify_with_state(b, &ctx_a, WorkerRetentionState::Clean),
                Ok(())
            );
            assert_eq!(
                slot.verify_with_state(b, &ctx_a, WorkerRetentionState::RetainingWork),
                Ok(())
            );
            assert_eq!(
                slot.verify_with_state(b_other, &ctx_a, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b))
            );
            assert_eq!(
                slot.verify_with_state(b, &ctx_b, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b))
            );

            // Legacy digest-only binding fails closed if mismatched or dirty, succeeds if clean.
            let mut legacy = WorkerSessionContextSlot::<u8>::new();
            assert_eq!(
                legacy.bind_or_verify_binding_with_state(b, WorkerRetentionState::Clean),
                Ok(())
            );
            assert_eq!(
                legacy.verify_with_state(b_other, &ctx_a, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b))
            );
            assert_eq!(
                legacy.verify_with_state(b, &ctx_a, WorkerRetentionState::RetainingWork),
                Err(WorkerSessionError::AlreadyBound(b))
            );
            assert_eq!(legacy.verify_with_state(b, &ctx_a, WorkerRetentionState::Clean), Ok(()));
        }
    }

    mod bind_or_verify_with_state {
        use super::*;

        #[test]
        fn adopts_initial_context_on_clean_legacy_binding_and_rejects_mismatch() {
            let b = sample_binding(b"adopt");
            let ctx_a = Context::try_new(vec![3u8]).unwrap_or_else(|_| Context::empty());
            let ctx_b = Context::try_new(vec![4u8]).unwrap_or_else(|_| Context::empty());
            let mut slot = WorkerSessionContextSlot::new();
            assert_eq!(
                slot.bind_or_verify_binding_with_state(b, WorkerRetentionState::Clean),
                Ok(())
            );
            assert_eq!(
                slot.bind_or_verify_with_state(b, &ctx_a, WorkerRetentionState::Clean),
                Ok(())
            );
            assert_eq!(slot.initial_context(), Some(&ctx_a));
            assert_eq!(
                slot.bind_or_verify_with_state(b, &ctx_b, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b))
            );
            assert_eq!(slot.initial_context(), Some(&ctx_a));
        }
    }

    mod bind_or_verify_binding_with_state {
        use super::*;

        #[test]
        fn delegates_to_inner_worker_session_slot() {
            let b1 = sample_binding(b"b1");
            let b2 = sample_binding(b"b2");
            let mut slot = WorkerSessionContextSlot::<u8>::new();
            assert_eq!(
                slot.bind_or_verify_binding_with_state(b1, WorkerRetentionState::RetainingWork),
                Err(WorkerSessionError::DirtyUnbound)
            );
            assert_eq!(
                slot.bind_or_verify_binding_with_state(b1, WorkerRetentionState::Clean),
                Ok(())
            );
            assert_eq!(
                slot.bind_or_verify_binding_with_state(b2, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b1))
            );
        }
    }
}

mod per_job_report_orderer {
    use super::super::{
        MAX_OUT_OF_ORDER_REPORTS_PER_JOB, PerJobReportOrderer, ReportOrderError,
        SequencedWorkerReport,
    };
    use super::*;
    use crate::domain::JobReportSeq;

    mod enqueue {
        use super::*;

        #[test]
        fn holds_out_of_order_succeeded_until_started_arrives_and_enforces_bounds() {
            let job = JobId::const_new::<1>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            assert_eq!(orderer.next_expected_seq(job), None);
            assert!(!orderer.is_job_tracked(job));
            assert!(!orderer.has_tracked_jobs());
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::Started { job },
                }),
                Err(ReportOrderError::UndispatchedJob { job })
            );
            orderer.register_job(job);
            assert!(orderer.is_job_tracked(job));
            assert!(orderer.has_tracked_jobs());
            assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::INITIAL));
            assert!(!orderer.has_pending_for_job(job));
            assert!(!orderer.has_any_pending());

            let succeeded = WorkerReport::Succeeded {
                job,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec![7],
                expansion: None,
            };
            // Succeeded(seq=2) arrives before Started(seq=1): held durably, not released yet.
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: succeeded.clone(),
                }),
                Ok(())
            );
            assert_eq!(orderer.buffered_out_of_order_len(job), 1);
            assert!(orderer.has_pending_for_job(job));
            assert!(orderer.has_any_pending());
            assert_eq!(orderer.poll_durable(), None);

            // Duplicate future seq=2 is rejected cleanly.
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: succeeded.clone(),
                }),
                Err(ReportOrderError::DuplicateBufferedSeq {
                    job,
                    seq: JobReportSeq::const_new::<2>(),
                })
            );

            // Started(seq=1) arrives: releases Started then Succeeded in strict order!
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job },
                }),
                Ok(())
            );
            assert_eq!(orderer.buffered_out_of_order_len(job), 0);
            assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::const_new::<3>()));

            // Stale seq=1 or seq=2 is rejected.
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job },
                }),
                Err(ReportOrderError::StaleReportSeq {
                    job,
                    expected: JobReportSeq::const_new::<3>(),
                    received: JobReportSeq::const_new::<1>(),
                })
            );

            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
            // Re-polling before acknowledge returns the same unacknowledged report.
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
            orderer.acknowledge(job);
            assert_eq!(orderer.poll_durable(), Some(succeeded));
            orderer.acknowledge(job);
            assert_eq!(orderer.poll_durable(), None);
            assert!(!orderer.has_pending_for_job(job));
        }

        #[test]
        fn enforces_per_job_buffer_cap_and_displays_all_errors() {
            let checked = (|| -> Option<()> {
                let job = JobId::const_new::<1>();
                let job2 = JobId::const_new::<2>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                orderer.register_job(job2);
                for offset in 0..MAX_OUT_OF_ORDER_REPORTS_PER_JOB {
                    let seq = JobReportSeq::try_from_u64(u64::try_from(offset + 2).ok()?)?;
                    assert_eq!(
                        orderer.enqueue(SequencedWorkerReport {
                            seq,
                            report: WorkerReport::Started { job: job2 },
                        }),
                        Ok(())
                    );
                }
                let overflow_seq = JobReportSeq::try_from_u64(
                    u64::try_from(MAX_OUT_OF_ORDER_REPORTS_PER_JOB + 2).ok()?,
                )?;
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: overflow_seq,
                        report: WorkerReport::Started { job: job2 },
                    }),
                    Err(ReportOrderError::BufferLimitExceeded {
                        job: job2,
                        max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
                    })
                );
                for err in [
                    ReportOrderError::UndispatchedJob { job },
                    ReportOrderError::StaleReportSeq {
                        job,
                        expected: JobReportSeq::const_new::<2>(),
                        received: JobReportSeq::const_new::<1>(),
                    },
                    ReportOrderError::DuplicateBufferedSeq {
                        job,
                        seq: JobReportSeq::const_new::<2>(),
                    },
                    ReportOrderError::BufferLimitExceeded {
                        job,
                        max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
                    },
                    ReportOrderError::SequenceExhausted { job },
                ] {
                    assert_ne!(err.to_string(), "");
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn exhausts_sequence_at_max_and_keeps_restore_monotonic() {
            let job = JobId::const_new::<9>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            orderer.acknowledge(job);
            assert_eq!(orderer.last_acknowledged_seq(job), None);

            orderer.restore_job(job, JobReportSeq::MAX);
            assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::MAX));
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::MAX,
                    report: WorkerReport::Started { job },
                }),
                Ok(())
            );
            assert_eq!(orderer.next_expected_seq(job), None);
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::MAX,
                    report: WorkerReport::InDoubt { job },
                }),
                Err(crate::ReportOrderError::SequenceExhausted { job })
            );
            orderer.restore_job(job, JobReportSeq::MAX);
            assert_eq!(orderer.next_expected_seq(job), None);
        }
    }

    mod register_job {
        use super::*;

        #[test]
        fn registers_new_job_at_initial_and_is_idempotent_without_rewinding() {
            let job = JobId::const_new::<10>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            assert!(!orderer.is_job_tracked(job));
            orderer.register_job(job);
            assert!(orderer.is_job_tracked(job));
            assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::INITIAL));
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::Started { job },
                }),
                Ok(())
            );
            orderer.register_job(job);
            assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::const_new::<2>()));
        }
    }

    mod restore_job {
        use super::*;

        #[test]
        fn retires_consumed_ready_and_unacknowledged_reports_without_affecting_other_jobs() {
            let job_a = JobId::const_new::<1>();
            let job_b = JobId::const_new::<2>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            orderer.register_job(job_a);
            orderer.register_job(job_b);

            // Queue job_a seq 1 (unacked), seq 2 (ready), seq 3 (ready), plus job_b seq 1.
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::InDoubt { job: job_a },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::Reconciled { job: job_a },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job: job_b },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<3>(),
                    report: WorkerReport::Failed { job: job_a, reason: FailureKind::TimedOut },
                }),
                Ok(())
            );

            // Poll seq 1 of job_a into unacknowledged slot.
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::InDoubt { job: job_a }));
            assert_eq!(orderer.unacknowledged_report(), Some(WorkerReport::InDoubt { job: job_a }));

            // Restore job_a to seq 3 (already <= current 4): MUST still retire seq 1 (unacked)
            // and seq 2 (ready), keeping job_b seq 1 and job_a seq 3 intact!
            orderer.restore_job(job_a, JobReportSeq::const_new::<3>());
            assert_eq!(orderer.unacknowledged_report(), None);
            assert_eq!(orderer.next_expected_seq(job_a), Some(JobReportSeq::const_new::<4>()));
            assert_eq!(orderer.last_acknowledged_seq(job_a), Some(JobReportSeq::const_new::<2>()));
            // job_b seq 1 is untouched and delivers next.
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: job_b }));
            // Restoring job_a to 1 does not clear job_b's unacknowledged report or rewind cursor.
            orderer.restore_job(job_a, JobReportSeq::INITIAL);
            assert_eq!(orderer.unacknowledged_report(), Some(WorkerReport::Started { job: job_b }));
            orderer.acknowledge(job_b);
            // job_a seq 3 delivers next; restoring job_a to 3 keeps seq 3 unacknowledged.
            assert_eq!(
                orderer.poll_durable(),
                Some(WorkerReport::Failed { job: job_a, reason: FailureKind::TimedOut })
            );
            orderer.restore_job(job_a, JobReportSeq::const_new::<3>());
            assert_eq!(
                orderer.unacknowledged_report(),
                Some(WorkerReport::Failed { job: job_a, reason: FailureKind::TimedOut })
            );
            orderer.acknowledge(job_a);
            assert_eq!(orderer.poll_durable(), None);
        }

        #[test]
        fn advances_past_gap_releases_contiguous_buffered_and_handles_exhausted_cursor() {
            let job = JobId::const_new::<7>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            orderer.register_job(job);
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::InDoubt { job },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<4>(),
                    report: WorkerReport::Reconciled { job },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<5>(),
                    report: WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<7>(),
                    report: WorkerReport::LateNotification { job, detail: "tail".to_owned() },
                }),
                Ok(())
            );

            // Restoring to 4 drops buffered seq 2, releases contiguous 4 and 5, keeps 7 buffered.
            orderer.restore_job(job, JobReportSeq::const_new::<4>());
            assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::const_new::<6>()));
            assert_eq!(orderer.buffered_out_of_order_len(job), 1);
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Reconciled { job }));
            orderer.acknowledge(job);
            assert_eq!(
                orderer.poll_durable(),
                Some(WorkerReport::Failed { job, reason: FailureKind::TimedOut })
            );
            orderer.acknowledge(job);

            // Exhaust at JobReportSeq::MAX and verify restore_job handles None cursor cleanly.
            let job_max = JobId::const_new::<8>();
            orderer.restore_job(job_max, JobReportSeq::MAX);
            assert_eq!(orderer.next_expected_seq(job_max), Some(JobReportSeq::MAX));
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::MAX,
                    report: WorkerReport::Started { job: job_max },
                }),
                Ok(())
            );
            assert_eq!(orderer.next_expected_seq(job_max), None);
            orderer.restore_job(job_max, JobReportSeq::MAX);
            assert_eq!(orderer.next_expected_seq(job_max), None);
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: job_max }));
            orderer.acknowledge(job_max);

            // Releasing a buffered JobReportSeq::MAX via restore_job exhausts the loop cursor.
            let job_max_buf = JobId::const_new::<9>();
            orderer.register_job(job_max_buf);
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::MAX,
                    report: WorkerReport::Started { job: job_max_buf },
                }),
                Ok(())
            );
            orderer.restore_job(job_max_buf, JobReportSeq::MAX);
            assert_eq!(orderer.next_expected_seq(job_max_buf), None);
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: job_max_buf }));
            orderer.acknowledge(job_max_buf);
        }
    }

    mod restore_job_cursor {
        use super::*;
        use crate::ReportOrderError;
        use crate::domain::JobReportCursor;

        #[test]
        fn retires_all_queues_and_exhausts_job_on_exhausted_cursor_and_fast_paths_acked() {
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            orderer.register_job(j1);
            orderer.register_job(j2);
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::Started { job: j1 },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::InDoubt { job: j1 },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<4>(),
                    report: WorkerReport::Reconciled { job: j1 },
                }),
                Ok(())
            );
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::Started { job: j2 },
                }),
                Ok(())
            );
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: j1 }));

            // Fast path after acknowledge: restoring already-acknowledged cursor preserves ready queue.
            orderer.acknowledge(j1);
            orderer.restore_job_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
            assert_eq!(orderer.last_acknowledged_seq(j1), Some(JobReportSeq::INITIAL));
            assert_eq!(orderer.next_expected_seq(j1), Some(JobReportSeq::const_new::<3>()));
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::InDoubt { job: j1 }));

            // Exhausted cursor retires unacknowledged, ready, and buffered reports for j1 only.
            orderer.restore_job_cursor(j1, JobReportCursor::Exhausted);
            assert_eq!(orderer.unacknowledged_report(), None);
            assert_eq!(orderer.next_expected_seq(j1), None);
            assert_eq!(orderer.last_acknowledged_seq(j1), Some(JobReportSeq::MAX));
            assert_eq!(orderer.buffered_out_of_order_len(j1), 0);
            assert!(!orderer.has_pending_for_job(j1));
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::MAX,
                    report: WorkerReport::Started { job: j1 },
                }),
                Err(ReportOrderError::SequenceExhausted { job: j1 })
            );
            // Sibling job j2 remains untouched.
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: j2 }));

            // Restoring cursor for j3 while j2 holds unacknowledged report leaves j2 untouched.
            let j3 = JobId::const_new::<3>();
            orderer.restore_job_cursor(j3, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
            assert_eq!(orderer.unacknowledged_report(), Some(WorkerReport::Started { job: j2 }));

            // Restoring Next(MAX) when next_expected is already None (MAX enqueued, unacknowledged)
            // advances last_acknowledged without panicking or reopening sequence space.
            let j4 = JobId::const_new::<4>();
            let max_minus_one = JobReportSeq::try_from_u64(JobReportSeq::MAX.as_u64() - 1);
            assert!(max_minus_one.is_some());
            if let Some(penultimate) = max_minus_one {
                orderer.restore_job_cursor(j4, JobReportCursor::Next(penultimate));
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: penultimate,
                        report: WorkerReport::Started { job: j4 },
                    }),
                    Ok(())
                );
                assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::MAX,
                        report: WorkerReport::InDoubt { job: j4 },
                    }),
                    Ok(())
                );
                assert_eq!(orderer.next_expected_seq(j4), None);
                orderer.restore_job_cursor(j4, JobReportCursor::Next(JobReportSeq::MAX));
                assert_eq!(orderer.last_acknowledged_seq(j4), Some(penultimate));
                assert_eq!(orderer.next_expected_seq(j4), None);
            }
        }
    }

    mod is_job_tracked {
        use super::*;

        #[test]
        fn reflects_registration_and_restoration_per_job() {
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            assert!(!orderer.is_job_tracked(j1));
            assert!(!orderer.is_job_tracked(j2));
            orderer.register_job(j1);
            assert!(orderer.is_job_tracked(j1));
            assert!(!orderer.is_job_tracked(j2));
            orderer.restore_job(j2, JobReportSeq::const_new::<2>());
            assert!(orderer.is_job_tracked(j2));
        }
    }

    mod has_tracked_jobs {
        use super::*;

        #[test]
        fn transitions_from_false_to_true_on_first_tracked_job() {
            let mut orderer = PerJobReportOrderer::<u8>::new();
            assert!(!orderer.has_tracked_jobs());
            orderer.register_job(JobId::const_new::<1>());
            assert!(orderer.has_tracked_jobs());
        }
    }

    mod last_acknowledged_seq {
        use super::*;

        #[test]
        fn tracks_highest_acknowledged_or_restored_sequence() {
            let job = JobId::const_new::<1>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            assert_eq!(orderer.last_acknowledged_seq(job), None);
            orderer.register_job(job);
            assert_eq!(orderer.last_acknowledged_seq(job), None);
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::Started { job },
                }),
                Ok(())
            );
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
            assert_eq!(orderer.last_acknowledged_seq(job), None);
            orderer.acknowledge(job);
            assert_eq!(orderer.last_acknowledged_seq(job), Some(JobReportSeq::INITIAL));
        }
    }

    mod next_expected_seq {
        use super::*;

        #[test]
        fn reports_none_untracked_then_advances_with_enqueue_and_restore() {
            let job = JobId::const_new::<1>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            assert_eq!(orderer.next_expected_seq(job), None);
            orderer.register_job(job);
            assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::INITIAL));
            orderer.restore_job(job, JobReportSeq::const_new::<4>());
            assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::const_new::<4>()));
        }
    }

    mod buffered_out_of_order_len {
        use super::*;

        #[test]
        fn counts_only_future_buffered_reports_for_target_job() {
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            assert_eq!(orderer.buffered_out_of_order_len(j1), 0);
            orderer.register_job(j1);
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<3>(),
                    report: WorkerReport::Started { job: j1 },
                }),
                Ok(())
            );
            assert_eq!(orderer.buffered_out_of_order_len(j1), 1);
            assert_eq!(orderer.buffered_out_of_order_len(j2), 0);
        }
    }

    mod unacknowledged_report {
        use super::*;

        #[test]
        fn exposes_current_polled_report_until_acknowledged() {
            let job = JobId::const_new::<1>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            orderer.register_job(job);
            assert_eq!(orderer.unacknowledged_report(), None);
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::Started { job },
                }),
                Ok(())
            );
            assert_eq!(orderer.unacknowledged_report(), None);
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
            assert_eq!(orderer.unacknowledged_report(), Some(WorkerReport::Started { job }));
            orderer.acknowledge(job);
            assert_eq!(orderer.unacknowledged_report(), None);
        }
    }

    mod unacknowledged_seq {
        use super::*;

        #[test]
        fn exposes_polled_report_sequence_until_acknowledged() {
            let job = JobId::const_new::<1>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            orderer.register_job(job);
            assert_eq!(orderer.unacknowledged_seq(), None);
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::INITIAL,
                    report: WorkerReport::Started { job },
                }),
                Ok(())
            );
            assert_eq!(orderer.unacknowledged_seq(), None);
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job }));
            assert_eq!(orderer.unacknowledged_seq(), Some(JobReportSeq::INITIAL));
            orderer.acknowledge(job);
            assert_eq!(orderer.unacknowledged_seq(), None);
        }
    }

    mod has_pending_for_job {
        use super::*;

        #[test]
        fn detects_buffered_ready_and_unacknowledged_reports_for_job() {
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            orderer.register_job(j1);
            assert!(!orderer.has_pending_for_job(j1));
            assert!(!orderer.has_pending_for_job(j2));
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::InDoubt { job: j1 },
                }),
                Ok(())
            );
            assert!(orderer.has_pending_for_job(j1));
            assert!(!orderer.has_pending_for_job(j2));
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job: j1 },
                }),
                Ok(())
            );
            assert!(orderer.has_pending_for_job(j1));
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::Started { job: j1 }));
            assert!(orderer.has_pending_for_job(j1));
            // Acknowledging a different job must leave j1's unacknowledged report intact.
            orderer.acknowledge(j2);
            assert_eq!(orderer.unacknowledged_report(), Some(WorkerReport::Started { job: j1 }));
            orderer.acknowledge(j1);
            assert!(orderer.has_pending_for_job(j1));
            assert_eq!(orderer.poll_durable(), Some(WorkerReport::InDoubt { job: j1 }));
            orderer.acknowledge(j1);
            assert!(!orderer.has_pending_for_job(j1));
        }
    }

    mod has_any_pending {
        use super::*;

        #[test]
        fn reflects_any_buffered_ready_or_unacknowledged_entry() {
            let j1 = JobId::const_new::<1>();
            let mut orderer = PerJobReportOrderer::<u8>::new();
            assert!(!orderer.has_any_pending());
            orderer.register_job(j1);
            assert!(!orderer.has_any_pending());
            assert_eq!(
                orderer.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::InDoubt { job: j1 },
                }),
                Ok(())
            );
            assert!(orderer.has_any_pending());
            orderer.restore_job(j1, JobReportSeq::const_new::<3>());
            assert!(!orderer.has_any_pending());
        }
    }

    mod default {
        use super::*;

        #[test]
        fn constructs_empty_orderer() {
            let orderer = PerJobReportOrderer::<u8>::default();
            assert!(!orderer.has_tracked_jobs());
            assert!(!orderer.has_any_pending());
        }
    }
}

mod ordered_worker_port {
    use std::collections::VecDeque;

    use super::super::{OrderedWorkerPort, SequencedWorkerReport};
    use super::*;
    use crate::domain::JobReportSeq;

    #[derive(Default, Clone)]
    struct StubWorker {
        reports: VecDeque<WorkerReport<u8>>,
        cancels: Vec<(JobId, CancelSignal)>,
        deadline: Option<symbiote_kernel::EpochMillis>,
        now_epoch: Option<symbiote_kernel::EpochMillis>,
        reject_dispatch: bool,
        guidance: Vec<(JobId, Vec<crate::SteeringGuidance>)>,
    }

    impl WorkerPort<u8> for StubWorker {
        fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
            if self.reject_dispatch {
                return Err(WorkerError::DispatchRejected("stub rejected".to_owned()));
            }
            Ok(())
        }

        fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
            self.cancels.push((job, signal));
        }

        fn producer_provenance(&self, _job: &DispatchedJob<u8>) -> crate::ProducerProvenance {
            crate::ProducerProvenance::Synthetic
        }

        fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
            self.reports.pop_front()
        }

        fn poll_durable_report(&mut self) -> Option<WorkerReport<u8>> {
            self.poll_report()
        }

        fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<u8>> {
            None
        }

        fn acknowledge_report(&mut self, _job: JobId) {}

        fn unacknowledged_report(&self) -> Option<WorkerReport<u8>> {
            None
        }

        fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
            None
        }

        fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
            WorkerJobOwnership::Unknown
        }

        fn next_job_deadline(
            &self,
            _target: super::super::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            self.deadline
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            self.now_epoch
        }

        fn session_binding(&self) -> Option<SessionBinding> {
            None
        }

        fn retention_state(&self) -> WorkerRetentionState {
            WorkerRetentionState::Clean
        }

        fn verify_session_binding(
            &self,
            expected: SessionBinding,
        ) -> Result<(), WorkerSessionError> {
            verify_worker_session_binding(self.session_binding(), self.retention_state(), expected)
        }

        fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&Context<u8>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            expected: SessionBinding,
            initial_context: &Context<u8>,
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
            initial_context: &Context<u8>,
        ) -> Result<(), WorkerSessionError> {
            self.verify_session_binding_with_context(binding, initial_context)?;
            self.bind_session(binding)
        }

        fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}

        fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[crate::SteeringGuidance]) {
            self.guidance.push((job, guidance.to_vec()));
        }
    }

    mod worker_port {
        use symbiote_kernel::SessionId;

        use super::*;
        use crate::domain::{SessionOriginDigest, WorkerSessionError, WorkerSessionSlot};

        #[derive(Default, Clone)]
        struct BindableWorker {
            session: WorkerSessionSlot,
            retaining: bool,
        }

        impl WorkerPort<u8> for BindableWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: CancelSignal) {}

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                None
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<u8>> {
                None
            }

            fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<u8>> {
                None
            }

            fn acknowledge_report(&mut self, _job: JobId) {}

            fn unacknowledged_report(&self) -> Option<WorkerReport<u8>> {
                None
            }

            fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
                None
            }

            fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
                WorkerJobOwnership::Unknown
            }

            fn next_job_deadline(
                &self,
                _target: JobDeadlineTarget,
            ) -> Option<symbiote_kernel::EpochMillis> {
                None
            }

            fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
                None
            }

            fn producer_provenance(&self, _job: &DispatchedJob<u8>) -> crate::ProducerProvenance {
                crate::ProducerProvenance::Synthetic
            }

            fn session_binding(&self) -> Option<SessionBinding> {
                self.session.binding()
            }

            fn retention_state(&self) -> WorkerRetentionState {
                if self.retaining {
                    WorkerRetentionState::RetainingWork
                } else {
                    WorkerRetentionState::Clean
                }
            }

            fn verify_session_binding(
                &self,
                expected: SessionBinding,
            ) -> Result<(), WorkerSessionError> {
                verify_worker_session_binding(
                    self.session_binding(),
                    self.retention_state(),
                    expected,
                )
            }

            fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
                let retention = self.retention_state();
                self.session.bind_or_verify_with_state(binding, retention)
            }

            fn session_initial_context(&self) -> Option<&Context<u8>> {
                None
            }

            fn verify_session_binding_with_context(
                &self,
                expected: SessionBinding,
                initial_context: &Context<u8>,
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
                initial_context: &Context<u8>,
            ) -> Result<(), WorkerSessionError> {
                self.verify_session_binding_with_context(binding, initial_context)?;
                self.bind_session(binding)
            }

            fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}

            fn deliver_steering_guidance(
                &mut self,
                _job: JobId,
                _guidance: &[crate::SteeringGuidance],
            ) {
            }
        }

        mod session_binding {
            use super::*;

            #[test]
            fn returns_own_binding_hides_inner_when_dirty_and_delegates_when_clean() {
                let b_a = SessionBinding::new(
                    SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"a"),
                );
                let mut inner = BindableWorker::default();
                assert_eq!(inner.bind_session(b_a), Ok(()));
                let mut port = OrderedWorkerPort::new(inner);
                assert_eq!(port.session_binding(), Some(b_a));

                // Tracked job on unbound wrapper reports None so preflight treats it as dirty unbound.
                port.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                assert_eq!(port.session_binding(), None);

                // Clean bound wrapper returns its own binding directly.
                let mut clean = OrderedWorkerPort::new(BindableWorker::default());
                assert_eq!(clean.session_binding(), None);
                assert_eq!(clean.bind_session(b_a), Ok(()));
                assert_eq!(clean.session_binding(), Some(b_a));
            }
        }

        mod retention_state {
            use super::*;

            #[test]
            fn aligns_with_bind_session_on_tracked_jobs_and_delegates_when_clean() {
                let mut port = OrderedWorkerPort::new(BindableWorker::default());
                assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
                port.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);

                let dirty_inner = OrderedWorkerPort::new(BindableWorker {
                    retaining: true,
                    ..Default::default()
                });
                assert_eq!(dirty_inner.retention_state(), WorkerRetentionState::RetainingWork);
            }
        }

        mod verify_session_binding {
            use super::*;

            #[test]
            fn rejects_dirty_unbound_foreign_own_binding_and_foreign_inner_swap() {
                let b_a = SessionBinding::new(
                    SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"a"),
                );
                let b_b = SessionBinding::new(
                    SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"b"),
                );

                let clean = OrderedWorkerPort::new(BindableWorker::default());
                assert_eq!(clean.verify_session_binding(b_a), Ok(()));

                let mut dirty = OrderedWorkerPort::new(BindableWorker::default());
                dirty.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                assert_eq!(
                    dirty.verify_session_binding(b_a),
                    Err(WorkerSessionError::DirtyUnbound)
                );

                let mut bound = OrderedWorkerPort::new(BindableWorker::default());
                assert_eq!(bound.bind_session(b_a), Ok(()));
                assert_eq!(bound.verify_session_binding(b_a), Ok(()));
                assert_eq!(
                    bound.verify_session_binding(b_b),
                    Err(WorkerSessionError::AlreadyBound(b_a))
                );

                let mut foreign_inner = BindableWorker::default();
                assert_eq!(foreign_inner.bind_session(b_b), Ok(()));
                *bound.inner_mut() = foreign_inner;
                assert_eq!(
                    bound.verify_session_binding(b_a),
                    Err(WorkerSessionError::AlreadyBound(b_b))
                );
            }
        }

        mod bind_session {
            use super::*;

            #[test]
            fn binds_clean_wrapper_idempotently_and_rejects_dirty_or_foreign() {
                let b_a = SessionBinding::new(
                    SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"a"),
                );
                let b_b = SessionBinding::new(
                    SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"b"),
                );

                let mut dirty = OrderedWorkerPort::new(BindableWorker::default());
                dirty.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                assert_eq!(dirty.bind_session(b_a), Err(WorkerSessionError::DirtyUnbound));

                let mut port = OrderedWorkerPort::new(BindableWorker::default());
                assert_eq!(port.bind_session(b_a), Ok(()));
                assert_eq!(port.bind_session(b_a), Ok(()));
                assert_eq!(port.bind_session(b_b), Err(WorkerSessionError::AlreadyBound(b_a)));

                let mut foreign_inner = BindableWorker::default();
                assert_eq!(foreign_inner.bind_session(b_b), Ok(()));
                *port.inner_mut() = foreign_inner;
                assert_eq!(port.bind_session(b_a), Err(WorkerSessionError::AlreadyBound(b_b)));
            }
        }

        mod session_initial_context {
            use super::*;
            use crate::domain::SessionOriginDigest;

            #[test]
            fn returns_wrapper_or_inner_initial_context() {
                let b = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"ordered-ctx"),
                );
                let ctx = Context::try_new(vec![5u8]).unwrap_or_else(|_| Context::empty());
                let mut port = OrderedWorkerPort::new(BindableWorker::default());
                assert_eq!(port.session_initial_context(), None);
                assert_eq!(port.bind_session_with_context(b, &ctx), Ok(()));
                assert_eq!(port.session_initial_context(), Some(&ctx));

                // Dirty unbound wrapper hides any inner initial context and returns None.
                let mut dirty = OrderedWorkerPort::new(BindableWorker::default());
                dirty.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                assert_eq!(dirty.session_initial_context(), None);
            }
        }

        mod verify_session_binding_with_context {
            use super::*;
            use crate::domain::{SessionOriginDigest, WorkerSessionError};

            #[test]
            fn rejects_same_binding_with_distinct_initial_context() {
                let b = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"ordered-collide"),
                );
                let ctx_a = Context::try_new(vec![1u8]).unwrap_or_else(|_| Context::empty());
                let ctx_b = Context::try_new(vec![2u8]).unwrap_or_else(|_| Context::empty());
                let mut port = OrderedWorkerPort::new(BindableWorker::default());
                assert_eq!(port.bind_session_with_context(b, &ctx_a), Ok(()));
                assert_eq!(port.verify_session_binding_with_context(b, &ctx_a), Ok(()));
                assert_eq!(
                    port.verify_session_binding_with_context(b, &ctx_b),
                    Err(WorkerSessionError::AlreadyBound(b))
                );
            }
        }

        mod bind_session_with_context {
            use super::*;
            use crate::domain::{SessionOriginDigest, WorkerSessionError};

            #[test]
            fn binds_once_and_rejects_dirty_unbound_or_distinct_context() {
                let b = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(b"ordered-bind-ctx"),
                );
                let ctx_a = Context::try_new(vec![1u8]).unwrap_or_else(|_| Context::empty());
                let ctx_b = Context::try_new(vec![2u8]).unwrap_or_else(|_| Context::empty());

                let mut dirty = OrderedWorkerPort::new(BindableWorker::default());
                dirty.restore_job_seq(JobId::const_new::<1>(), JobReportSeq::INITIAL);
                assert_eq!(
                    dirty.bind_session_with_context(b, &ctx_a),
                    Err(WorkerSessionError::DirtyUnbound)
                );

                let mut port = OrderedWorkerPort::new(BindableWorker::default());
                assert_eq!(port.bind_session_with_context(b, &ctx_a), Ok(()));
                assert_eq!(port.bind_session_with_context(b, &ctx_a), Ok(()));
                assert_eq!(
                    port.bind_session_with_context(b, &ctx_b),
                    Err(WorkerSessionError::AlreadyBound(b))
                );

                // Clean wrapper propagates inner bind_session_with_context mismatch errors.
                let b_other = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<2>(),
                    SessionOriginDigest::from_bytes(b"ordered-bind-other"),
                );
                let mut foreign_inner = BindableWorker::default();
                assert_eq!(foreign_inner.bind_session(b_other), Ok(()));
                let mut wrapped_foreign = OrderedWorkerPort::new(foreign_inner);
                assert_eq!(
                    wrapped_foreign.bind_session_with_context(b, &ctx_a),
                    Err(WorkerSessionError::AlreadyBound(b_other))
                );
            }
        }

        mod restore_job_report_cursor {
            use super::*;
            use crate::domain::JobReportCursor;

            #[test]
            fn delegates_to_orderer_restore_job_cursor() {
                let job = JobId::const_new::<5>();
                let mut port = OrderedWorkerPort::new(StubWorker::default());
                port.restore_job_report_cursor(
                    job,
                    JobReportCursor::Next(JobReportSeq::const_new::<3>()),
                );
                assert_eq!(
                    port.orderer().next_expected_seq(job),
                    Some(JobReportSeq::const_new::<3>())
                );
                port.restore_job_report_cursor(job, JobReportCursor::Exhausted);
                assert_eq!(port.orderer().next_expected_seq(job), None);
                assert_eq!(port.orderer().last_acknowledged_seq(job), Some(JobReportSeq::MAX));
            }
        }

        mod dispatch_with_guidance {
            use super::*;

            #[test]
            fn forwards_guidance_and_skips_registration_on_rejected_dispatch() {
                let checked = (|| -> Option<()> {
                    let job = JobId::const_new::<1>();
                    let text = crate::SteeringGuidance::try_new("focus".to_owned()).ok()?;
                    let guidance = vec![text];
                    let with_guidance = |port: &mut OrderedWorkerPort<StubWorker, u8>| {
                        let input =
                            EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty());
                        let dispatched = DispatchedJob {
                            job_id: job,
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<1>(),
                            input,
                            deadline_epoch_ms: None,
                        };
                        port.dispatch_with_guidance(dispatched, &guidance)
                    };

                    let mut port = OrderedWorkerPort::new(StubWorker::default());
                    let sample = DispatchedJob {
                        job_id: job,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    assert!(matches!(
                        port.producer_provenance(&sample),
                        crate::ProducerProvenance::Synthetic
                    ));
                    assert!(matches!(
                        port.steered_producer_provenance(&sample, &guidance),
                        crate::ProducerProvenance::Synthetic
                    ));
                    port.deliver_steering_guidance(job, &guidance);
                    assert_eq!(port.inner().guidance, [(job, guidance.clone())]);
                    assert!(!port.orderer().is_job_tracked(job));
                    assert_eq!(with_guidance(&mut port), Ok(()));
                    assert_eq!(port.inner().guidance.len(), 2);
                    assert!(port.orderer().is_job_tracked(job));

                    let mut refusing = OrderedWorkerPort::new(StubWorker {
                        reject_dispatch: true,
                        ..StubWorker::default()
                    });
                    assert_eq!(
                        with_guidance(&mut refusing),
                        Err(WorkerError::DispatchRejected("stub rejected".to_owned()))
                    );
                    assert!(!refusing.orderer().is_job_tracked(job));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod unacknowledged_report_seq {
            use super::*;
            use crate::domain::JobReportCursor;

            #[test]
            fn returns_none_for_unsequenced_and_exact_seq_for_ordered_port() {
                let stub = StubWorker::default();
                assert_eq!(stub.unacknowledged_report_seq(), None);

                let job = JobId::const_new::<5>();
                let mut port = OrderedWorkerPort::new(stub);
                port.restore_job_report_cursor(
                    job,
                    JobReportCursor::Next(JobReportSeq::const_new::<3>()),
                );
                assert_eq!(port.unacknowledged_report_seq(), None);
                assert_eq!(
                    port.enqueue_sequenced_report(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<3>(),
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job }));
                assert_eq!(port.unacknowledged_report_seq(), Some(JobReportSeq::const_new::<3>()));
                port.acknowledge_report(job);
                assert_eq!(port.unacknowledged_report_seq(), None);
            }
        }

        mod next_job_deadline {
            use super::*;

            mod item {
                use super::*;

                #[test]
                fn delegates_to_inner_worker() {
                    let target = crate::JobDeadlineTarget {
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        capability: CapabilityId::const_new::<1>(),
                    };
                    let deadline = symbiote_kernel::EpochMillis::from_millis(1_700_000_005_000);
                    let port = OrderedWorkerPort::new(StubWorker {
                        deadline: Some(deadline),
                        ..StubWorker::default()
                    });
                    assert_eq!(port.next_job_deadline(target), Some(deadline));

                    let none_port = OrderedWorkerPort::new(StubWorker::default());
                    assert_eq!(none_port.next_job_deadline(target), None);
                }
            }
        }

        mod current_epoch_millis {
            use super::*;

            mod item {
                use super::*;

                #[test]
                fn delegates_to_inner_worker() {
                    let now = symbiote_kernel::EpochMillis::from_millis(1_700_000_000_000);
                    let port = OrderedWorkerPort::new(StubWorker {
                        now_epoch: Some(now),
                        ..StubWorker::default()
                    });
                    assert_eq!(port.current_epoch_millis(), Some(now));

                    let none_port = OrderedWorkerPort::new(StubWorker::default());
                    assert_eq!(none_port.current_epoch_millis(), None);
                }
            }
        }

        mod dispatch {
            use super::*;

            #[test]
            fn propagates_dispatch_rejection_without_tracking_job() {
                let job = JobId::const_new::<11>();
                let dispatched = DispatchedJob {
                    job_id: job,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    deadline_epoch_ms: None,
                };
                let mut failing = OrderedWorkerPort::new(StubWorker {
                    reject_dispatch: true,
                    ..StubWorker::default()
                });
                assert_eq!(
                    failing.dispatch(dispatched),
                    Err(WorkerError::DispatchRejected("stub rejected".to_owned()))
                );
                assert!(!failing.orderer().is_job_tracked(job));
            }
        }

        mod send_cancel {
            use super::*;

            #[test]
            fn forwards_cancel_signals_to_inner_worker() {
                let job = JobId::const_new::<11>();
                let checked = symbiote_event_log::EventId::try_new(1, 5).ok().map(|token| {
                    let mut port = OrderedWorkerPort::new(StubWorker::default());
                    port.send_cancel(job, CancelSignal::FenceRetired);
                    port.send_cancel(job, CancelSignal::Requested(token));
                    assert_eq!(
                        port.inner().cancels,
                        vec![
                            (job, CancelSignal::FenceRetired),
                            (job, CancelSignal::Requested(token)),
                        ]
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod poll_sequenced_report {
            use super::*;

            #[test]
            fn drains_ordered_sequenced_reports_and_updates_last_acknowledged() {
                let job = JobId::const_new::<12>();
                let dispatched = DispatchedJob {
                    job_id: job,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    deadline_epoch_ms: None,
                };
                let mut port = OrderedWorkerPort::new(StubWorker::default());
                assert_eq!(port.dispatch(dispatched), Ok(()));
                assert_eq!(port.poll_sequenced_report(), None);
                let seq1 = SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job },
                };
                let seq2 = SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::Failed { job, reason: FailureKind::TimedOut },
                };
                assert_eq!(port.enqueue_sequenced_report(seq2.clone()), Ok(()));
                assert_eq!(port.poll_sequenced_report(), None);
                assert_eq!(port.enqueue_sequenced_report(seq1.clone()), Ok(()));
                assert_eq!(port.poll_durable_report(), Some(seq1.report.clone()));
                assert_eq!(port.poll_sequenced_report(), Some(seq1));
                assert_eq!(port.poll_sequenced_report(), Some(seq2));
                assert_eq!(
                    port.orderer().last_acknowledged_seq(job),
                    Some(JobReportSeq::const_new::<2>())
                );
                assert_eq!(port.poll_sequenced_report(), None);
            }
        }

        mod poll_report {
            use super::*;

            #[test]
            fn returns_ready_report_and_acknowledges_it_immediately() {
                let job = JobId::const_new::<11>();
                let dispatched = DispatchedJob {
                    job_id: job,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    deadline_epoch_ms: None,
                };
                let mut port = OrderedWorkerPort::new(StubWorker::default());
                assert_eq!(port.dispatch(dispatched), Ok(()));
                assert_eq!(port.poll_report(), None);
                assert_eq!(
                    port.enqueue_sequenced_report(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                assert_eq!(port.poll_report(), Some(WorkerReport::Started { job }));
                assert_eq!(port.unacknowledged_report(), None);
                assert_eq!(
                    port.orderer().last_acknowledged_seq(job),
                    Some(JobReportSeq::const_new::<1>())
                );
                assert_eq!(port.poll_report(), None);
            }
        }
    }

    mod enqueue_sequenced_report {
        use super::*;

        #[test]
        fn preserves_ownership_and_retention_while_future_reports_wait() {
            let job = JobId::const_new::<3>();
            let mut port = OrderedWorkerPort::new(StubWorker::default());
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            assert_eq!(port.retention_state(), WorkerRetentionState::Clean);

            let dispatched = DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            };
            assert_eq!(port.dispatch(dispatched), Ok(()));

            let succeeded = WorkerReport::Succeeded {
                job,
                outcome: GuardTag::const_new::<1>(),
                context_delta: vec![9],
                expansion: None,
            };
            assert_eq!(
                port.enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: succeeded.clone(),
                }),
                Ok(())
            );
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Owned);
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            assert_eq!(port.poll_durable_report(), None);

            assert_eq!(
                port.enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job },
                }),
                Ok(())
            );
            assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job }));
            assert_eq!(port.unacknowledged_report(), Some(WorkerReport::Started { job }));
            port.acknowledge_report(job);
            assert_eq!(port.poll_durable_report(), Some(succeeded));
            port.acknowledge_report(job);
            assert_eq!(port.poll_durable_report(), None);
            assert_eq!(port.job_ownership(job), WorkerJobOwnership::Unknown);
            // Unbound orderer still retains tracked job cursors and refuses fresh binding.
            assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            let fresh_binding = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<1>(),
                crate::domain::SessionOriginDigest::from_bytes(b"fresh-after-unbound-dispatch"),
            );
            assert_eq!(
                port.bind_session(fresh_binding),
                Err(crate::domain::WorkerSessionError::DirtyUnbound)
            );
            assert_eq!(port.inner().cancels.len(), 0);
            assert_eq!(port.into_inner().reports.len(), 0);
        }
    }

    mod restore_job_seq {
        use super::*;

        #[test]
        fn retires_stale_ready_and_unacknowledged_reports_on_wrapper_restore() {
            let job = JobId::const_new::<1>();
            let mut port = OrderedWorkerPort::new(StubWorker::default());
            let dispatched = DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            };
            assert_eq!(port.dispatch(dispatched), Ok(()));
            assert_eq!(
                port.enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::InDoubt { job },
                }),
                Ok(())
            );
            let mut saved_ready = port.clone();
            assert_eq!(port.poll_durable_report(), Some(WorkerReport::InDoubt { job }));
            let mut saved_unacked = port.clone();

            // Restoring saved wrapper with stale ready InDoubt(1) to cursor 3 retires it.
            saved_ready.restore_job_seq(job, JobReportSeq::const_new::<3>());
            assert_eq!(saved_ready.poll_durable_report(), None);
            assert_eq!(
                saved_ready.orderer().next_expected_seq(job),
                Some(JobReportSeq::const_new::<3>())
            );

            // Restoring saved wrapper with stale unacked InDoubt(1) to cursor 3 retires it.
            saved_unacked.restore_job_seq(job, JobReportSeq::const_new::<3>());
            assert_eq!(saved_unacked.unacknowledged_report(), None);
            assert_eq!(saved_unacked.poll_durable_report(), None);
            assert_eq!(
                saved_unacked.enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<3>(),
                    report: WorkerReport::Reconciled { job },
                }),
                Ok(())
            );
            assert_eq!(saved_unacked.poll_durable_report(), Some(WorkerReport::Reconciled { job }));
        }
    }

    mod restore_job_cursor {
        use super::*;
        use crate::ReportOrderError;
        use crate::domain::JobReportCursor;

        #[test]
        fn preserves_exhausted_cursor_state_on_wrapper() {
            let job = JobId::const_new::<7>();
            let mut port = OrderedWorkerPort::<_, u8>::new(StubWorker::default());
            port.restore_job_cursor(job, JobReportCursor::Exhausted);
            assert!(port.orderer().is_job_tracked(job));
            assert_eq!(port.orderer().next_expected_seq(job), None);
            assert_eq!(port.orderer().last_acknowledged_seq(job), Some(JobReportSeq::MAX));
            assert_eq!(
                port.enqueue_sequenced_report(SequencedWorkerReport {
                    seq: JobReportSeq::MAX,
                    report: WorkerReport::Started { job },
                }),
                Err(ReportOrderError::SequenceExhausted { job })
            );
        }
    }

    mod drain_inner_sequenced {
        use std::collections::VecDeque;

        use super::*;
        use crate::domain::JobReportCursor;
        use crate::worker::{DrainSequencedAction, classify_drain_enqueue_outcome};
        use crate::{
            EpochMillis, MAX_OUT_OF_ORDER_REPORTS_PER_JOB, ProducerProvenance, ReportOrderError,
            SteeringGuidance,
        };

        #[derive(Default)]
        struct SequencedInnerWorker {
            queued: VecDeque<SequencedWorkerReport<u8>>,
            acked: Vec<JobId>,
            restored: Vec<(JobId, JobReportCursor)>,
        }

        impl WorkerPort<u8> for SequencedInnerWorker {
            fn dispatch(&mut self, _job: DispatchedJob<u8>) -> Result<(), WorkerError> {
                Ok(())
            }

            fn send_cancel(&mut self, _job: JobId, _signal: CancelSignal) {}

            fn producer_provenance(&self, _job: &DispatchedJob<u8>) -> ProducerProvenance {
                ProducerProvenance::Synthetic
            }

            fn poll_report(&mut self) -> Option<WorkerReport<u8>> {
                self.queued.pop_front().map(|s| s.report)
            }

            fn poll_durable_report(&mut self) -> Option<WorkerReport<u8>> {
                self.queued.front().map(|s| s.report.clone())
            }

            fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<u8>> {
                self.queued.front().cloned()
            }

            fn acknowledge_report(&mut self, job: JobId) {
                self.acked.push(job);
                if self.queued.front().is_some_and(|s| s.report.job_id() == job) {
                    drop(self.queued.pop_front());
                }
            }

            fn unacknowledged_report(&self) -> Option<WorkerReport<u8>> {
                self.queued.front().map(|s| s.report.clone())
            }

            fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
                self.queued.front().map(|s| s.seq)
            }

            fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
                if self.queued.iter().any(|s| s.report.job_id() == job) {
                    WorkerJobOwnership::Owned
                } else {
                    WorkerJobOwnership::Unknown
                }
            }

            fn next_job_deadline(&self, _target: JobDeadlineTarget) -> Option<EpochMillis> {
                None
            }

            fn current_epoch_millis(&self) -> Option<EpochMillis> {
                None
            }

            fn session_binding(&self) -> Option<SessionBinding> {
                None
            }

            fn retention_state(&self) -> WorkerRetentionState {
                retention_state_from_unacknowledged(!self.queued.is_empty())
            }

            fn verify_session_binding(
                &self,
                expected: SessionBinding,
            ) -> Result<(), WorkerSessionError> {
                verify_worker_session_binding(
                    self.session_binding(),
                    self.retention_state(),
                    expected,
                )
            }

            fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
                Ok(())
            }

            fn session_initial_context(&self) -> Option<&Context<u8>> {
                None
            }

            fn verify_session_binding_with_context(
                &self,
                expected: SessionBinding,
                _initial_context: &Context<u8>,
            ) -> Result<(), WorkerSessionError> {
                self.verify_session_binding(expected)
            }

            fn bind_session_with_context(
                &mut self,
                binding: SessionBinding,
                _initial_context: &Context<u8>,
            ) -> Result<(), WorkerSessionError> {
                self.bind_session(binding)
            }

            fn restore_job_report_cursor(&mut self, job: JobId, cursor: JobReportCursor) {
                self.restored.push((job, cursor));
            }

            fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[SteeringGuidance]) {}
        }

        #[test]
        fn classifies_all_drain_enqueue_outcomes() {
            let job = JobId::const_new::<1>();
            let s1 = JobReportSeq::const_new::<1>();
            let s2 = JobReportSeq::const_new::<2>();
            assert_eq!(classify_drain_enqueue_outcome(Ok(()), true), DrainSequencedAction::Stop);
            assert_eq!(
                classify_drain_enqueue_outcome(Ok(()), false),
                DrainSequencedAction::AckAndContinue
            );
            assert_eq!(
                classify_drain_enqueue_outcome(
                    Err(ReportOrderError::StaleReportSeq { job, expected: s2, received: s1 }),
                    false,
                ),
                DrainSequencedAction::AckAndContinue
            );
            assert_eq!(
                classify_drain_enqueue_outcome(
                    Err(ReportOrderError::DuplicateBufferedSeq { job, seq: s2 }),
                    false,
                ),
                DrainSequencedAction::AckAndContinue
            );
            assert_eq!(
                classify_drain_enqueue_outcome(
                    Err(ReportOrderError::UndispatchedJob { job }),
                    false,
                ),
                DrainSequencedAction::Stop
            );
            assert_eq!(
                classify_drain_enqueue_outcome(
                    Err(ReportOrderError::SequenceExhausted { job }),
                    false,
                ),
                DrainSequencedAction::Stop
            );
            assert_eq!(
                classify_drain_enqueue_outcome(
                    Err(ReportOrderError::BufferLimitExceeded {
                        job,
                        max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
                    }),
                    false,
                ),
                DrainSequencedAction::Stop
            );
        }

        #[test]
        fn drains_out_of_order_and_stale_inner_reports_and_forwards_cursor_and_ack() {
            let job = JobId::const_new::<1>();
            let dispatched = DispatchedJob {
                job_id: job,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            };
            let mut port = OrderedWorkerPort::new(SequencedInnerWorker::default());
            assert_eq!(port.dispatch(dispatched), Ok(()));
            // Out-of-order seq=2 followed by seq=1: drain buffers seq=2, acks inner, then pulls seq=1.
            port.inner_mut().queued.push_back(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::Succeeded {
                    job,
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec![9],
                    expansion: None,
                },
            });
            port.inner_mut().queued.push_back(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job },
            });

            assert_eq!(port.poll_durable_report(), Some(WorkerReport::Started { job }));
            assert_eq!(port.unacknowledged_report_seq(), Some(JobReportSeq::const_new::<1>()));
            port.acknowledge_report(job);
            assert_eq!(
                port.poll_sequenced_report(),
                Some(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::Succeeded {
                        job,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec![9],
                        expansion: None,
                    },
                })
            );
            assert!(port.inner().queued.is_empty());
            port.acknowledge_report(job);
            assert_eq!(port.poll_durable_report(), None);

            // Forwarded restore_job_report_cursor reaches inner worker too.
            let cursor = JobReportCursor::Next(JobReportSeq::const_new::<5>());
            port.restore_job_report_cursor(job, cursor);
            assert_eq!(port.inner().restored, vec![(job, cursor)]);

            // Stale report from inner is acknowledged and skipped; valid seq=5 is delivered.
            port.inner_mut().queued.push_back(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::InDoubt { job },
            });
            port.inner_mut().queued.push_back(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<5>(),
                report: WorkerReport::Reconciled { job },
            });
            assert_eq!(port.poll_report(), Some(WorkerReport::Reconciled { job }));
            assert!(port.inner().queued.is_empty());
            port.acknowledge_report(job);
            assert_eq!(port.poll_durable_report(), None);
        }
    }
}

mod job_report_sequencer {
    use super::*;
    use crate::JobReportSequencer;
    use crate::domain::JobReportCursor;

    #[test]
    fn allocates_monotonic_sequences_prunes_on_terminal_and_restores_cursors() {
        let mut seq = JobReportSequencer::new();
        assert!(seq.is_empty());
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let j3 = JobId::const_new::<3>();

        // Unregistered job starts at INITIAL and advances on non-terminal reports.
        assert_eq!(seq.next_seq(j1, false), Some(JobReportSeq::INITIAL));
        assert_eq!(seq.next_expected(j1), Some(JobReportSeq::const_new::<2>()));
        assert!(!seq.is_empty());
        // Terminal report emits seq=2 and prunes j1 from tracking map.
        assert_eq!(seq.next_seq(j1, true), Some(JobReportSeq::const_new::<2>()));
        assert_eq!(seq.next_expected(j1), None);
        assert!(seq.is_empty());

        // restore_cursor before register_job preserves the higher floor.
        seq.restore_cursor(j2, JobReportCursor::Next(JobReportSeq::const_new::<4>()));
        seq.register_job(j2);
        assert_eq!(seq.next_expected(j2), Some(JobReportSeq::const_new::<4>()));
        // Monotonic floor never moves backwards.
        seq.restore_cursor(j2, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
        assert_eq!(seq.next_expected(j2), Some(JobReportSeq::const_new::<4>()));
        // Advances forward when higher cursor arrives.
        seq.restore_cursor(j2, JobReportCursor::Next(JobReportSeq::const_new::<7>()));
        assert_eq!(seq.next_expected(j2), Some(JobReportSeq::const_new::<7>()));

        // Exhausted cursor stays exhausted and next_seq returns None.
        seq.restore_cursor(j3, JobReportCursor::Exhausted);
        seq.restore_cursor(j3, JobReportCursor::Next(JobReportSeq::const_new::<9>()));
        assert_eq!(seq.next_expected(j3), None);
        assert_eq!(seq.next_seq(j3, false), None);
    }
}

mod cancel_signal_and_held_jobs {
    use symbiote_event_log::ProducerId;

    use super::*;
    use crate::{CancelSignal, DeterministicEnv, RuntimeEnv, ownership_among, retention_of};

    #[test]
    fn cancel_signal_merge_preserves_requested_over_fence_and_adopts_new_requests() {
        let mut env = DeterministicEnv::new();
        let ev1 = env.next_event_id(ProducerId::const_new::<1>()).ok();
        let ev2 = env.next_event_id(ProducerId::const_new::<1>()).ok();
        assert!(ev1.is_some() && ev2.is_some());
        let (Some(ev1), Some(ev2)) = (ev1, ev2) else {
            return;
        };

        assert_eq!(CancelSignal::FenceRetired.cancel_event(), None);
        assert_eq!(CancelSignal::Requested(ev1).cancel_event(), Some(ev1));
        let interrupted = CancelSignal::Interrupted;
        assert_eq!(interrupted.cancel_event(), None);
        for weaker in [CancelSignal::FenceRetired, interrupted] {
            assert_eq!(weaker.merge(interrupted), interrupted);
            assert_eq!(interrupted.merge(weaker), interrupted);
        }
        let request = CancelSignal::Requested(ev1);
        assert_eq!(request.merge(interrupted), request);
        assert_eq!(interrupted.merge(request), request);

        assert_eq!(
            CancelSignal::FenceRetired.merge(CancelSignal::FenceRetired),
            CancelSignal::FenceRetired
        );
        assert_eq!(
            CancelSignal::FenceRetired.merge(CancelSignal::Requested(ev1)),
            CancelSignal::Requested(ev1)
        );
        assert_eq!(
            CancelSignal::Requested(ev1).merge(CancelSignal::FenceRetired),
            CancelSignal::Requested(ev1)
        );
        assert_eq!(
            CancelSignal::Requested(ev1).merge(CancelSignal::Requested(ev2)),
            CancelSignal::Requested(ev2)
        );

        assert_eq!(
            CancelSignal::merge_option(None, CancelSignal::FenceRetired),
            CancelSignal::FenceRetired
        );
        assert_eq!(
            CancelSignal::merge_option(None, CancelSignal::Requested(ev1)),
            CancelSignal::Requested(ev1)
        );
        assert_eq!(
            CancelSignal::merge_option(
                Some(CancelSignal::Requested(ev1)),
                CancelSignal::FenceRetired
            ),
            CancelSignal::Requested(ev1)
        );
        assert_eq!(
            CancelSignal::merge_option(
                Some(CancelSignal::FenceRetired),
                CancelSignal::Requested(ev2)
            ),
            CancelSignal::Requested(ev2)
        );
    }

    #[test]
    fn ownership_among_and_retention_of_agree_on_held_job_iterators() {
        let j1 = JobId::const_new::<1>();
        let j2 = JobId::const_new::<2>();
        let empty: [JobId; 0] = [];
        let non_empty = [j1];

        assert_eq!(ownership_among(&mut empty.into_iter(), j1), WorkerJobOwnership::Unknown);
        assert_eq!(retention_of(&mut empty.into_iter()), WorkerRetentionState::Clean);

        assert_eq!(ownership_among(&mut non_empty.into_iter(), j1), WorkerJobOwnership::Owned);
        assert_eq!(ownership_among(&mut non_empty.into_iter(), j2), WorkerJobOwnership::Unknown);
        assert_eq!(retention_of(&mut non_empty.into_iter()), WorkerRetentionState::RetainingWork);
    }
}
