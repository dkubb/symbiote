use proptest::prelude::*;
use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, sequence,
};
use symbiote_context::Context;
use symbiote_kernel::{CapabilityId, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId};
use symbiote_petri::GuardTag;

use super::{
    CancelSignal, DispatchedJob, ExpansionProposal, JobDeadlineTarget, SequencedWorkerReport,
    WorkerError, WorkerPort, WorkerReport, retention_state_from_unacknowledged,
    verify_worker_session_binding, verify_worker_session_context_match,
};
use crate::domain::{
    JobReportCursor, JobReportSeq, SessionBinding, WorkerJobOwnership, WorkerRetentionState,
    WorkerSessionError,
};

mod cancel_signal {
    mod merge_option {
        use proptest::prelude::*;
        use symbiote_event_log::EventId;

        use super::super::CancelSignal;

        proptest! {
            #[test]
            fn keeps_the_last_request_or_the_strongest_stop(
                requests in prop::collection::vec(0..3u8, 1..=32),
            ) {
                let mut signal = None;
                let mut latest = CancelSignal::FenceRetired;
                for (index, requested) in requests.into_iter().enumerate() {
                    let incoming = if requested == 2 {
                        let event = EventId::try_new(1, index as u64 + 1)
                            .map_err(|err| TestCaseError::fail(err.to_string()))?;
                        latest = CancelSignal::Requested(event);
                        latest
                    } else if requested == 1 {
                        if latest == CancelSignal::FenceRetired {
                            latest = CancelSignal::Interrupted;
                        }
                        CancelSignal::Interrupted
                    } else {
                        CancelSignal::FenceRetired
                    };

                    let merged = CancelSignal::merge_option(signal, incoming);

                    prop_assert_eq!(merged, latest);
                    signal = Some(merged);
                }
            }
        }
    }
}

mod expansion_proposal {
    use super::*;

    mod resolve {
        use super::*;

        proptest! {
            #[test]
            fn latest_matches_highest_registered_version(
                versions in prop::collection::btree_set(1u16..=64, 1..=8)
            ) {
                let mut catalog = InMemoryPatternCatalog::new();
                let id = PatternId::try_new("prop/expand".to_owned());
                if let Ok(pid) = id {
                    let mut expected_max = None;
                    for raw_ver in versions {
                        if let (Some(ver), Some(cap)) = (
                            PatternVersion::try_from_u16(raw_ver),
                            CapabilityId::try_from_u16(raw_ver),
                        ) && let Ok(wf) = sequence(vec![cap])
                        {
                            prop_assert!(
                                catalog
                                    .register(Pattern::new(pid.clone(), ver, wf.clone()))
                                    .is_ok()
                            );
                            expected_max = Some(wf);
                        }
                    }
                    let proposal = ExpansionProposal::PatternRef { id: pid.clone(), version: None };
                    prop_assert_eq!(proposal.resolve(&catalog), expected_max);
                    let missing = ExpansionProposal::PatternRef {
                        id: pid,
                        version: Some(PatternVersion::const_new::<99>()),
                    };
                    prop_assert_eq!(missing.resolve(&catalog), None);
                }
            }
        }
    }

    mod resolve_with_pattern {
        use super::*;

        proptest! {
            #[test]
            fn resolves_inline_exact_version_and_latest_with_exact_pattern_version(
                versions in prop::collection::btree_set(1u16..=64, 1..=8),
                pick_idx in any::<usize>(),
            ) {
                let mut catalog = InMemoryPatternCatalog::new();
                if let Ok(pid) = PatternId::try_new("prop/resolve_with_pattern".to_owned()) {
                    let mut registered = Vec::new();
                    for raw_ver in versions {
                        if let (Some(ver), Some(cap)) = (
                            PatternVersion::try_from_u16(raw_ver),
                            CapabilityId::try_from_u16(raw_ver),
                        ) && let Ok(wf) = sequence(vec![cap])
                        {
                            prop_assert!(
                                catalog
                                    .register(Pattern::new(pid.clone(), ver, wf.clone()))
                                    .is_ok()
                            );
                            registered.push((ver, wf));
                        }
                    }
                    if let Some((latest_ver, latest_wf)) = registered.last().cloned() {
                        let (picked_ver, picked_wf) =
                            registered[pick_idx % registered.len()].clone();
                        prop_assert_eq!(
                            ExpansionProposal::Inline(picked_wf.clone())
                                .resolve_with_pattern(&catalog),
                            Some((picked_wf.clone(), None))
                        );
                        prop_assert_eq!(
                            ExpansionProposal::PatternRef {
                                id: pid.clone(),
                                version: Some(picked_ver),
                            }
                            .resolve_with_pattern(&catalog),
                            Some((picked_wf, Some((pid.clone(), picked_ver))))
                        );
                        prop_assert_eq!(
                            ExpansionProposal::PatternRef { id: pid.clone(), version: None }
                                .resolve_with_pattern(&catalog),
                            Some((latest_wf, Some((pid.clone(), latest_ver))))
                        );
                        prop_assert_eq!(
                            ExpansionProposal::PatternRef {
                                id: pid,
                                version: Some(PatternVersion::const_new::<99>()),
                            }
                            .resolve_with_pattern(&catalog),
                            None
                        );
                    }
                }
            }
        }
    }
}

mod worker_report {
    use super::*;

    mod job_id {
        use symbiote_event_log::EventId;

        use super::*;

        proptest! {
            #[test]
            fn matches_embedded_job_id_across_all_variants(
                raw_job in 1u64..=10_000,
                variant in 0u8..9,
            ) {
                if let (Some(job), Ok(cancel_event)) =
                    (JobId::try_from_u64(raw_job), EventId::try_new(1, raw_job))
                {
                    let report = match variant {
                        0 => WorkerReport::<u8>::Started { job },
                        1 => WorkerReport::InDoubt { job },
                        2 => WorkerReport::Reconciled { job },
                        3 => WorkerReport::RetryEvidence {
                            job,
                            evidence: RetrySafetyEvidence::typed_semantics(
                                RetryWitnessId::const_new::<1>(),
                            ),
                        },
                        4 | 5 => WorkerReport::CancelAcknowledged { job, cancel_event },
                        6 => WorkerReport::Succeeded {
                            job,
                            outcome: GuardTag::const_new::<1>(),
                            context_delta: Vec::new(),
                            expansion: None,
                        },
                        7 => WorkerReport::Failed {
                            job,
                            reason: FailureKind::CapabilityError,
                        },
                        _ => WorkerReport::LateNotification {
                            job,
                            detail: "late".to_owned(),
                        },
                    };
                    prop_assert_eq!(report.job_id(), job);
                }
            }
        }
    }
}

mod worker_port {
    use std::collections::VecDeque;

    use super::*;

    #[derive(Default)]
    struct PropMinimalWorker {
        reports: VecDeque<WorkerReport<u8>>,
    }

    impl WorkerPort<u8> for PropMinimalWorker {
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

    proptest! {
        #[test]
        fn defaults_drain_reports_and_report_unknown_ownership(
            raw_jobs in prop::collection::vec(1u64..=10_000, 0..=8)
        ) {
            let mut worker = PropMinimalWorker::default();
            let binding = SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<1>(),
                crate::domain::SessionOriginDigest::from_bytes(b"prop-worker"),
            );
            prop_assert_eq!(worker.session_binding(), None);
            prop_assert_eq!(worker.unacknowledged_report(), None);
            prop_assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
            prop_assert_eq!(worker.bind_session(binding), Ok(()));
            prop_assert_eq!(worker.session_binding(), None);
            prop_assert_eq!(worker.unacknowledged_report(), None);
            prop_assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);
            let mut expected = Vec::new();
            for raw in raw_jobs {
                if let Some(job) = JobId::try_from_u64(raw) {
                    prop_assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
                    let report = WorkerReport::Started { job };
                    worker.reports.push_back(report.clone());
                    expected.push(report);
                }
            }
            for report in expected {
                let polled = worker.poll_durable_report();
                prop_assert_eq!(polled.as_ref(), Some(&report));
                worker.acknowledge_report(report.job_id());
                prop_assert_eq!(
                    worker.job_ownership(report.job_id()),
                    WorkerJobOwnership::Unknown
                );
            }
            prop_assert_eq!(worker.poll_durable_report(), None);
        }
    }

    mod unacknowledged_report_seq {
        use super::*;

        proptest! {
            #[test]
            fn always_defaults_to_none(raw_job in 1u64..=10_000) {
                let Some(job) = JobId::try_from_u64(raw_job) else {
                    return Err(TestCaseError::fail("valid job"));
                };
                let mut worker = PropMinimalWorker::default();
                worker.reports.push_back(WorkerReport::Started { job });
                prop_assert_eq!(worker.unacknowledged_report_seq(), None);
                drop(worker.poll_durable_report());
                prop_assert_eq!(worker.unacknowledged_report_seq(), None);
            }
        }
    }

    mod restore_job_report_cursor {
        use super::*;
        use crate::domain::{JobReportCursor, JobReportSeq};

        proptest! {
            #[test]
            fn defaults_to_no_op_for_any_cursor(
                raw_job in 1u64..=10_000,
                raw_seq in prop::option::of(1u64..=64),
            ) {
                let Some(job) = JobId::try_from_u64(raw_job) else {
                    return Err(TestCaseError::fail("valid job"));
                };
                let cursor = raw_seq
                    .and_then(JobReportSeq::try_from_u64)
                    .map_or(JobReportCursor::Exhausted, JobReportCursor::Next);
                let mut worker = PropMinimalWorker::default();
                worker.restore_job_report_cursor(job, cursor);
                prop_assert_eq!(worker.unacknowledged_report_seq(), None);
                prop_assert_eq!(worker.poll_durable_report(), None);
            }
        }
    }

    mod session_initial_context {
        use super::*;

        proptest! {
            #[test]
            fn defaults_to_none_regardless_of_reports(raw_job in 1u64..=1_000) {
                let Some(job) = JobId::try_from_u64(raw_job) else {
                    return Err(TestCaseError::fail("valid job"));
                };
                let mut worker = PropMinimalWorker::default();
                worker.reports.push_back(WorkerReport::Started { job });
                prop_assert_eq!(worker.session_initial_context(), None);
            }
        }
    }

    mod verify_session_binding_with_context {
        use super::*;
        use crate::domain::SessionOriginDigest;

        proptest! {
            #[test]
            fn accepts_clean_minimal_worker_for_any_context(item in any::<u8>()) {
                let binding = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(&[item]),
                );
                let Ok(ctx) = Context::try_new(vec![item]) else {
                    return Err(TestCaseError::fail("valid ctx"));
                };
                let worker = PropMinimalWorker::default();
                prop_assert_eq!(worker.verify_session_binding_with_context(binding, &ctx), Ok(()));
            }
        }
    }

    mod bind_session_with_context {
        use super::*;
        use crate::domain::SessionOriginDigest;

        proptest! {
            #[test]
            fn delegates_cleanly_on_minimal_worker(item in any::<u8>()) {
                let binding = SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    SessionOriginDigest::from_bytes(&[item]),
                );
                let Ok(ctx) = Context::try_new(vec![item]) else {
                    return Err(TestCaseError::fail("valid ctx"));
                };
                let mut worker = PropMinimalWorker::default();
                prop_assert_eq!(worker.bind_session_with_context(binding, &ctx), Ok(()));
            }
        }
    }
}

mod worker_session_context_slot {
    use super::*;
    use crate::WorkerSessionContextSlot;
    use crate::domain::{SessionOriginDigest, WorkerSessionError};

    fn make_binding(raw_sid: u64, tag: u8) -> Result<SessionBinding, TestCaseError> {
        let Some(sid) = symbiote_kernel::SessionId::try_from_u64(raw_sid) else {
            return Err(TestCaseError::fail("valid sid"));
        };
        Ok(SessionBinding::new(sid, SessionOriginDigest::from_bytes(&[tag])))
    }

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn always_starts_unbound(_unit in any::<u8>()) {
                let slot = WorkerSessionContextSlot::<u8>::new();
                prop_assert_eq!(slot.binding(), None);
                prop_assert_eq!(slot.initial_context(), None);
            }
        }
    }

    mod binding {
        use super::*;

        proptest! {
            #[test]
            fn tracks_bound_session(raw_sid in 1u64..=1_000, tag in any::<u8>(), item in any::<u8>()) {
                let binding = make_binding(raw_sid, tag)?;
                let Ok(ctx) = Context::try_new(vec![item]) else {
                    return Err(TestCaseError::fail("valid ctx"));
                };
                let mut slot = WorkerSessionContextSlot::new();
                prop_assert_eq!(slot.binding(), None);
                prop_assert_eq!(
                    slot.bind_or_verify_with_state(binding, &ctx, WorkerRetentionState::Clean),
                    Ok(())
                );
                prop_assert_eq!(slot.binding(), Some(binding));
            }
        }
    }

    mod initial_context {
        use super::*;

        proptest! {
            #[test]
            fn tracks_exact_bound_context(raw_sid in 1u64..=1_000, item in any::<u8>()) {
                let binding = make_binding(raw_sid, item)?;
                let Ok(ctx) = Context::try_new(vec![item]) else {
                    return Err(TestCaseError::fail("valid ctx"));
                };
                let mut slot = WorkerSessionContextSlot::new();
                prop_assert_eq!(slot.initial_context(), None);
                prop_assert_eq!(
                    slot.bind_or_verify_with_state(binding, &ctx, WorkerRetentionState::Clean),
                    Ok(())
                );
                prop_assert_eq!(slot.initial_context(), Some(&ctx));
            }
        }
    }

    mod verify_with_state {
        use super::*;

        proptest! {
            #[test]
            fn separates_same_binding_with_distinct_contexts(
                raw_sid in 1u64..=1_000,
                a in any::<u8>(),
                b in any::<u8>(),
            ) {
                prop_assume!(a != b);
                let binding = make_binding(raw_sid, 0)?;
                let (Ok(ctx_a), Ok(ctx_b)) = (Context::try_new(vec![a]), Context::try_new(vec![b])) else {
                    return Err(TestCaseError::fail("valid ctx"));
                };
                let mut slot = WorkerSessionContextSlot::new();
                prop_assert_eq!(
                    slot.bind_or_verify_with_state(binding, &ctx_a, WorkerRetentionState::Clean),
                    Ok(())
                );
                prop_assert_eq!(
                    slot.verify_with_state(binding, &ctx_a, WorkerRetentionState::RetainingWork),
                    Ok(())
                );
                prop_assert_eq!(
                    slot.verify_with_state(binding, &ctx_b, WorkerRetentionState::Clean),
                    Err(WorkerSessionError::AlreadyBound(binding))
                );
            }
        }
    }

    mod bind_or_verify_with_state {
        use super::*;

        proptest! {
            #[test]
            fn rejects_dirty_unbound_and_colliding_context_without_overwriting(
                raw_sid in 1u64..=1_000,
                a in any::<u8>(),
                b in any::<u8>(),
            ) {
                prop_assume!(a != b);
                let binding = make_binding(raw_sid, 1)?;
                let (Ok(ctx_a), Ok(ctx_b)) = (Context::try_new(vec![a]), Context::try_new(vec![b])) else {
                    return Err(TestCaseError::fail("valid ctx"));
                };
                let mut slot = WorkerSessionContextSlot::new();
                prop_assert_eq!(
                    slot.bind_or_verify_with_state(binding, &ctx_a, WorkerRetentionState::RetainingWork),
                    Err(WorkerSessionError::DirtyUnbound)
                );
                prop_assert_eq!(
                    slot.bind_or_verify_with_state(binding, &ctx_a, WorkerRetentionState::Clean),
                    Ok(())
                );
                prop_assert_eq!(
                    slot.bind_or_verify_with_state(binding, &ctx_b, WorkerRetentionState::Clean),
                    Err(WorkerSessionError::AlreadyBound(binding))
                );
                prop_assert_eq!(slot.initial_context(), Some(&ctx_a));
            }
        }
    }

    mod bind_or_verify_binding_with_state {
        use super::*;

        proptest! {
            #[test]
            fn enforces_write_once_binding(
                raw_sid in 1u64..=1_000,
                tag_a in any::<u8>(),
                tag_b in any::<u8>(),
            ) {
                prop_assume!(tag_a != tag_b);
                let b_a = make_binding(raw_sid, tag_a)?;
                let b_b = make_binding(raw_sid, tag_b)?;
                let mut slot = WorkerSessionContextSlot::<u8>::new();
                prop_assert_eq!(
                    slot.bind_or_verify_binding_with_state(b_a, WorkerRetentionState::Clean),
                    Ok(())
                );
                prop_assert_eq!(
                    slot.bind_or_verify_binding_with_state(b_b, WorkerRetentionState::Clean),
                    Err(WorkerSessionError::AlreadyBound(b_a))
                );
            }
        }
    }
}

mod per_job_report_orderer {
    use super::super::{PerJobReportOrderer, SequencedWorkerReport};
    use super::*;
    use crate::domain::JobReportSeq;

    mod enqueue {
        use super::*;

        proptest! {
            #[test]
            fn arbitrary_permutation_delivers_strict_ascending_order_per_job(
                perm in Just((1u64..=8).collect::<Vec<u64>>()).prop_shuffle(),
            ) {
                let job = JobId::const_new::<1>();
                let mut orderer = PerJobReportOrderer::<u8>::new();
                orderer.register_job(job);
                for seq_raw in perm {
                    if let Some(seq) = JobReportSeq::try_from_u64(seq_raw) {
                        let report = WorkerReport::LateNotification {
                            job,
                            detail: seq_raw.to_string(),
                        };
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport { seq, report }),
                            Ok(())
                        );
                    }
                }
                let mut delivered = Vec::new();
                while let Some(report) = orderer.poll_durable() {
                    if let WorkerReport::LateNotification { detail, .. } = report {
                        delivered.push(detail);
                    }
                    orderer.acknowledge(job);
                }
                let expected: Vec<String> = (1u64..=8).map(|n| n.to_string()).collect();
                prop_assert_eq!(delivered, expected);
                prop_assert!(!orderer.has_any_pending());
            }
        }
    }

    mod register_job {
        use super::*;

        proptest! {
            #[test]
            fn registers_any_job_idempotently(raw_job in 1u64..=10_000) {
                if let Some(job) = JobId::try_from_u64(raw_job) {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    prop_assert!(!orderer.is_job_tracked(job));
                    orderer.register_job(job);
                    prop_assert!(orderer.is_job_tracked(job));
                    prop_assert_eq!(orderer.next_expected_seq(job), Some(JobReportSeq::INITIAL));
                    orderer.restore_job(job, JobReportSeq::const_new::<3>());
                    orderer.register_job(job);
                    prop_assert_eq!(
                        orderer.next_expected_seq(job),
                        Some(JobReportSeq::const_new::<3>())
                    );
                }
            }
        }
    }

    mod restore_job {
        use super::*;

        proptest! {
            #[test]
            fn retires_all_sequences_below_restored_cursor_across_all_queues(
                raw_a in 1u64..=5_000,
                raw_b in 5_001u64..=10_000,
                ready_count in 1u64..=5,
                restore_at in 1u64..=7,
                poll_first in any::<bool>(),
                exhaust_max in any::<bool>(),
            ) {
                if let (Some(job_a), Some(job_b), Some(target)) = (
                    JobId::try_from_u64(raw_a),
                    JobId::try_from_u64(raw_b),
                    JobReportSeq::try_from_u64(restore_at),
                ) {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    orderer.register_job(job_a);
                    orderer.register_job(job_b);
                    for s in 1..=ready_count {
                        if let Some(seq) = JobReportSeq::try_from_u64(s) {
                            prop_assert_eq!(
                                orderer.enqueue(SequencedWorkerReport {
                                    seq,
                                    report: WorkerReport::LateNotification {
                                        job: job_a,
                                        detail: s.to_string(),
                                    },
                                }),
                                Ok(())
                            );
                        }
                    }
                    prop_assert_eq!(
                        orderer.enqueue(SequencedWorkerReport {
                            seq: JobReportSeq::INITIAL,
                            report: WorkerReport::Started { job: job_b },
                        }),
                        Ok(())
                    );
                    // Also add a future buffered report at ready_count + 2.
                    if let Some(future_seq) = JobReportSeq::try_from_u64(ready_count + 2) {
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq: future_seq,
                                report: WorkerReport::LateNotification {
                                    job: job_a,
                                    detail: (ready_count + 2).to_string(),
                                },
                            }),
                            Ok(())
                        );
                    }
                    if poll_first {
                        drop(orderer.poll_durable());
                    }
                    orderer.restore_job(job_a, target);
                    if restore_at > 1 {
                        prop_assert_eq!(
                            orderer.last_acknowledged_seq(job_a),
                            JobReportSeq::try_from_u64(restore_at - 1)
                        );
                    }
                    let mut seen_a = Vec::new();
                    let mut seen_b = false;
                    while let Some(rep) = orderer.poll_durable() {
                        let j = rep.job_id();
                        match rep {
                            WorkerReport::LateNotification { job, detail } if job == job_a => {
                                if let Ok(n) = detail.parse::<u64>() {
                                    seen_a.push(n);
                                }
                            }
                            WorkerReport::Started { job } if job == job_b => {
                                seen_b = true;
                            }
                            _ => {}
                        }
                        orderer.acknowledge(j);
                    }
                    prop_assert!(seen_b);
                    prop_assert!(seen_a.iter().all(|&n| n >= restore_at));

                    if exhaust_max {
                        orderer.restore_job(job_b, JobReportSeq::MAX);
                        prop_assert_eq!(
                            orderer.enqueue(SequencedWorkerReport {
                                seq: JobReportSeq::MAX,
                                report: WorkerReport::InDoubt { job: job_b },
                            }),
                            Ok(())
                        );
                        orderer.restore_job(job_b, JobReportSeq::MAX);
                        prop_assert_eq!(orderer.next_expected_seq(job_b), None);
                    }
                }
            }
        }
    }

    mod restore_job_cursor {
        use super::*;
        use crate::ReportOrderError;
        use crate::domain::JobReportCursor;

        proptest! {
            #[test]
            fn exhausted_cursor_always_retires_pending_and_blocks_all_sequences(
                raw_job in 1u64..=1_000,
                seq_raw in 1u64..=8,
                poll_first in any::<bool>(),
            ) {
                let (Some(job), Some(seq)) = (JobId::try_from_u64(raw_job), JobReportSeq::try_from_u64(seq_raw))
                else {
                    return Err(TestCaseError::fail("valid job/seq"));
                };
                let mut orderer = PerJobReportOrderer::<u8>::new();
                orderer.register_job(job);
                prop_assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::INITIAL,
                        report: WorkerReport::Started { job },
                    }),
                    Ok(())
                );
                if poll_first {
                    drop(orderer.poll_durable());
                }
                orderer.restore_job_cursor(job, JobReportCursor::Exhausted);
                prop_assert_eq!(orderer.next_expected_seq(job), None);
                prop_assert_eq!(orderer.last_acknowledged_seq(job), Some(JobReportSeq::MAX));
                prop_assert!(!orderer.has_pending_for_job(job));
                prop_assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq,
                        report: WorkerReport::InDoubt { job },
                    }),
                    Err(ReportOrderError::SequenceExhausted { job })
                );
                prop_assert_eq!(
                    orderer.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::MAX,
                        report: WorkerReport::InDoubt { job },
                    }),
                    Err(ReportOrderError::SequenceExhausted { job })
                );
            }
        }
    }

    mod is_job_tracked {
        use super::*;

        proptest! {
            #[test]
            fn returns_true_only_for_registered_or_restored_jobs(
                raw_tracked in 1u64..=5_000,
                raw_other in 5_001u64..=10_000,
            ) {
                if let (Some(tracked), Some(other)) =
                    (JobId::try_from_u64(raw_tracked), JobId::try_from_u64(raw_other))
                {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    prop_assert!(!orderer.is_job_tracked(tracked));
                    orderer.register_job(tracked);
                    prop_assert!(orderer.is_job_tracked(tracked));
                    prop_assert!(!orderer.is_job_tracked(other));
                }
            }
        }
    }

    mod has_tracked_jobs {
        use super::*;

        proptest! {
            #[test]
            fn matches_whether_any_job_was_registered(raw_job in 1u64..=10_000) {
                if let Some(job) = JobId::try_from_u64(raw_job) {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    prop_assert!(!orderer.has_tracked_jobs());
                    orderer.register_job(job);
                    prop_assert!(orderer.has_tracked_jobs());
                }
            }
        }
    }

    mod last_acknowledged_seq {
        use super::*;

        proptest! {
            #[test]
            fn matches_last_acknowledged_sequence_number(
                raw_job in 1u64..=10_000,
                count in 1u64..=5,
            ) {
                if let Some(job) = JobId::try_from_u64(raw_job) {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    prop_assert_eq!(orderer.last_acknowledged_seq(job), None);
                    orderer.register_job(job);
                    for s in 1..=count {
                        if let Some(seq) = JobReportSeq::try_from_u64(s) {
                            prop_assert_eq!(
                                orderer.enqueue(SequencedWorkerReport {
                                    seq,
                                    report: WorkerReport::Started { job },
                                }),
                                Ok(())
                            );
                            prop_assert!(orderer.poll_durable().is_some());
                            orderer.acknowledge(job);
                            prop_assert_eq!(orderer.last_acknowledged_seq(job), Some(seq));
                        }
                    }
                }
            }
        }
    }

    mod next_expected_seq {
        use super::*;

        proptest! {
            #[test]
            fn tracks_next_expected_cursor_monotonically(
                raw_job in 1u64..=10_000,
                cursor_raw in 1u64..=100,
            ) {
                if let (Some(job), Some(cursor)) =
                    (JobId::try_from_u64(raw_job), JobReportSeq::try_from_u64(cursor_raw))
                {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    prop_assert_eq!(orderer.next_expected_seq(job), None);
                    orderer.restore_job(job, cursor);
                    prop_assert_eq!(orderer.next_expected_seq(job), Some(cursor));
                }
            }
        }
    }

    mod buffered_out_of_order_len {
        use super::*;

        proptest! {
            #[test]
            fn equals_count_of_distinct_future_sequences(
                raw_job in 1u64..=10_000,
                seqs in prop::collection::btree_set(2u64..=12, 0..=8),
            ) {
                if let Some(job) = JobId::try_from_u64(raw_job) {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    prop_assert_eq!(orderer.buffered_out_of_order_len(job), 0);
                    orderer.register_job(job);
                    for s in &seqs {
                        if let Some(seq) = JobReportSeq::try_from_u64(*s) {
                            prop_assert_eq!(
                                orderer.enqueue(SequencedWorkerReport {
                                    seq,
                                    report: WorkerReport::Started { job },
                                }),
                                Ok(())
                            );
                        }
                    }
                    prop_assert_eq!(orderer.buffered_out_of_order_len(job), seqs.len());
                }
            }
        }
    }

    mod unacknowledged_report {
        use super::*;

        proptest! {
            #[test]
            fn matches_polled_report_until_acknowledge(raw_job in 1u64..=10_000) {
                if let Some(job) = JobId::try_from_u64(raw_job) {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    orderer.register_job(job);
                    prop_assert_eq!(orderer.unacknowledged_report(), None);
                    prop_assert_eq!(
                        orderer.enqueue(SequencedWorkerReport {
                            seq: JobReportSeq::INITIAL,
                            report: WorkerReport::Started { job },
                        }),
                        Ok(())
                    );
                    let polled = orderer.poll_durable();
                    prop_assert_eq!(orderer.unacknowledged_report(), polled);
                    orderer.acknowledge(job);
                    prop_assert_eq!(orderer.unacknowledged_report(), None);
                }
            }
        }
    }

    mod unacknowledged_seq {
        use super::*;

        proptest! {
            #[test]
            fn matches_polled_report_seq_until_acknowledge(
                raw_job in 1u64..=10_000,
                seq_raw in 1u64..=64,
            ) {
                if let (Some(job), Some(seq)) =
                    (JobId::try_from_u64(raw_job), JobReportSeq::try_from_u64(seq_raw))
                {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    orderer.restore_job(job, seq);
                    prop_assert_eq!(orderer.unacknowledged_seq(), None);
                    prop_assert_eq!(
                        orderer.enqueue(SequencedWorkerReport {
                            seq,
                            report: WorkerReport::Started { job },
                        }),
                        Ok(())
                    );
                    drop(orderer.poll_durable());
                    prop_assert_eq!(orderer.unacknowledged_seq(), Some(seq));
                    orderer.acknowledge(job);
                    prop_assert_eq!(orderer.unacknowledged_seq(), None);
                }
            }
        }
    }

    mod has_pending_for_job {
        use super::*;

        proptest! {
            #[test]
            fn reflects_pending_reports_across_all_queues(
                raw_a in 1u64..=5_000,
                raw_b in 5_001u64..=10_000,
            ) {
                if let (Some(job_a), Some(job_b)) = (JobId::try_from_u64(raw_a), JobId::try_from_u64(raw_b)) {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    orderer.register_job(job_a);
                    prop_assert!(!orderer.has_pending_for_job(job_a));
                    prop_assert!(!orderer.has_pending_for_job(job_b));
                    prop_assert_eq!(
                        orderer.enqueue(SequencedWorkerReport {
                            seq: JobReportSeq::const_new::<2>(),
                            report: WorkerReport::InDoubt { job: job_a },
                        }),
                        Ok(())
                    );
                    prop_assert!(orderer.has_pending_for_job(job_a));
                    prop_assert!(!orderer.has_pending_for_job(job_b));
                    prop_assert_eq!(
                        orderer.enqueue(SequencedWorkerReport {
                            seq: JobReportSeq::INITIAL,
                            report: WorkerReport::Started { job: job_a },
                        }),
                        Ok(())
                    );
                    drop(orderer.poll_durable());
                    prop_assert!(orderer.has_pending_for_job(job_a));
                    orderer.acknowledge(job_a);
                    prop_assert!(orderer.has_pending_for_job(job_a));
                    drop(orderer.poll_durable());
                    orderer.acknowledge(job_a);
                    prop_assert!(!orderer.has_pending_for_job(job_a));
                }
            }
        }
    }

    mod has_any_pending {
        use super::*;

        proptest! {
            #[test]
            fn is_true_whenever_any_queue_holds_a_report(raw_job in 1u64..=10_000) {
                if let Some(job) = JobId::try_from_u64(raw_job) {
                    let mut orderer = PerJobReportOrderer::<u8>::new();
                    prop_assert!(!orderer.has_any_pending());
                    orderer.register_job(job);
                    prop_assert!(!orderer.has_any_pending());
                    prop_assert_eq!(
                        orderer.enqueue(SequencedWorkerReport {
                            seq: JobReportSeq::INITIAL,
                            report: WorkerReport::Started { job },
                        }),
                        Ok(())
                    );
                    prop_assert!(orderer.has_any_pending());
                    drop(orderer.poll_durable());
                    prop_assert!(orderer.has_any_pending());
                    orderer.acknowledge(job);
                    prop_assert!(!orderer.has_any_pending());
                }
            }
        }
    }
}

mod ordered_worker_port {
    use symbiote_context::{Context, EffectiveInput};
    use symbiote_kernel::{ROOT_SCOPE_ID, SessionId};
    use symbiote_petri::TransitionId;

    use super::super::{
        JobDeadlineTarget, OrderedWorkerPort, ReportOrderError, SequencedWorkerReport,
    };
    use super::*;
    use crate::domain::{JobReportSeq, SessionOriginDigest, WorkerSessionError, WorkerSessionSlot};

    #[derive(Default)]
    struct PropInnerWorker {
        session: WorkerSessionSlot,
        retaining: bool,
    }

    impl WorkerPort<u8> for PropInnerWorker {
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
            verify_worker_session_binding(self.session_binding(), self.retention_state(), expected)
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

    fn make_dispatch(job: JobId) -> DispatchedJob<u8> {
        DispatchedJob {
            job_id: job,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
            deadline_epoch_ms: None,
        }
    }

    mod enqueue_sequenced_report {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn rejects_undispatched_and_orders_any_dispatched_permutation(
                raw_dispatched in 1u64..=1_000,
                raw_undispatched in 1_001u64..=2_000,
                perm in Just((1u64..=6).collect::<Vec<u64>>()).prop_shuffle(),
            ) {
                if let (Some(dispatched), Some(undispatched)) = (
                    JobId::try_from_u64(raw_dispatched),
                    JobId::try_from_u64(raw_undispatched),
                ) {
                    let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                    prop_assert_eq!(
                        port.enqueue_sequenced_report(SequencedWorkerReport {
                            seq: JobReportSeq::INITIAL,
                            report: WorkerReport::Started { job: undispatched },
                        }),
                        Err(ReportOrderError::UndispatchedJob { job: undispatched })
                    );
                    prop_assert_eq!(port.dispatch(make_dispatch(dispatched)), Ok(()));
                    for seq_raw in perm {
                        if let Some(seq) = JobReportSeq::try_from_u64(seq_raw) {
                            prop_assert_eq!(
                                port.enqueue_sequenced_report(SequencedWorkerReport {
                                    seq,
                                    report: WorkerReport::LateNotification {
                                        job: dispatched,
                                        detail: seq_raw.to_string(),
                                    },
                                }),
                                Ok(())
                            );
                        }
                    }
                    let mut delivered = Vec::new();
                    while let Some(report) = port.poll_durable_report() {
                        if let WorkerReport::LateNotification { detail, .. } = report {
                            delivered.push(detail);
                        }
                        port.acknowledge_report(dispatched);
                    }
                    let expected: Vec<String> = (1u64..=6).map(|n| n.to_string()).collect();
                    prop_assert_eq!(delivered, expected);
                }
            }
        }
    }

    mod restore_job_seq {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn advances_cursor_monotonically_and_releases_subsequent_reports(
                raw_job in 1u64..=1_000,
                first_next in 2u64..=6,
                second_next in 1u64..=8,
                poll_before_restore in any::<bool>(),
            ) {
                if let (Some(job), Some(s1), Some(s2)) = (
                    JobId::try_from_u64(raw_job),
                    JobReportSeq::try_from_u64(first_next),
                    JobReportSeq::try_from_u64(second_next),
                ) {
                    let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                    prop_assert_eq!(port.dispatch(make_dispatch(job)), Ok(()));
                    prop_assert_eq!(
                        port.enqueue_sequenced_report(SequencedWorkerReport {
                            seq: JobReportSeq::INITIAL,
                            report: WorkerReport::InDoubt { job },
                        }),
                        Ok(())
                    );
                    if poll_before_restore {
                        drop(port.poll_durable_report());
                    }
                    port.restore_job_seq(job, s1);
                    port.restore_job_seq(job, s2);
                    prop_assert_eq!(port.unacknowledged_report(), None);
                    prop_assert_eq!(port.poll_durable_report(), None);
                    let effective_raw = first_next.max(second_next);
                    if let Some(effective) = JobReportSeq::try_from_u64(effective_raw) {
                        prop_assert_eq!(
                            port.orderer().next_expected_seq(job),
                            Some(effective)
                        );
                        if effective_raw > 1
                            && let Some(stale) = JobReportSeq::try_from_u64(effective_raw - 1)
                        {
                            prop_assert_eq!(
                                port.enqueue_sequenced_report(SequencedWorkerReport {
                                    seq: stale,
                                    report: WorkerReport::Started { job },
                                }),
                                Err(ReportOrderError::StaleReportSeq {
                                    job,
                                    expected: effective,
                                    received: stale,
                                })
                            );
                        }
                        prop_assert_eq!(
                            port.enqueue_sequenced_report(SequencedWorkerReport {
                                seq: effective,
                                report: WorkerReport::Started { job },
                            }),
                            Ok(())
                        );
                        prop_assert_eq!(
                            port.poll_durable_report(),
                            Some(WorkerReport::Started { job })
                        );
                    }
                }
            }
        }
    }

    mod restore_job_cursor {
        use super::*;
        use crate::domain::JobReportCursor;

        proptest! {
            #[test]
            fn restores_next_or_exhausted_cursor_monotonically(
                raw_job in 1u64..=1_000,
                raw_seq in prop::option::of(1u64..=32),
            ) {
                let Some(job) = JobId::try_from_u64(raw_job) else {
                    return Err(TestCaseError::fail("valid job"));
                };
                let cursor = raw_seq
                    .and_then(JobReportSeq::try_from_u64)
                    .map_or(JobReportCursor::Exhausted, JobReportCursor::Next);
                let mut port = OrderedWorkerPort::<_, u8>::new(PropInnerWorker::default());
                port.restore_job_cursor(job, cursor);
                prop_assert_eq!(port.orderer().next_expected_seq(job), cursor.next_seq());
                if cursor.is_exhausted() {
                    prop_assert_eq!(port.orderer().last_acknowledged_seq(job), Some(JobReportSeq::MAX));
                }
            }
        }
    }

    struct PropDeadlineWorker {
        deadline: Option<symbiote_kernel::EpochMillis>,
        now_epoch: Option<symbiote_kernel::EpochMillis>,
    }

    impl WorkerPort<u8> for PropDeadlineWorker {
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

        fn producer_provenance(&self, _job: &DispatchedJob<u8>) -> crate::ProducerProvenance {
            crate::ProducerProvenance::Synthetic
        }

        fn next_job_deadline(
            &self,
            _target: JobDeadlineTarget,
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

        fn deliver_steering_guidance(
            &mut self,
            _job: JobId,
            _guidance: &[crate::SteeringGuidance],
        ) {
        }
    }

    mod worker_port {
        use super::*;

        mod session_binding {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn reflects_own_binding_or_clean_inner_and_hides_inner_when_dirty(
                    salt in 1u8..=250,
                    raw_job in 1u64..=1_000,
                ) {
                    if let Some(job) = JobId::try_from_u64(raw_job) {
                        let binding = SessionBinding::new(
                            SessionId::const_new::<1>(),
                            SessionOriginDigest::from_bytes(&[salt]),
                        );
                        let mut inner = PropInnerWorker::default();
                        prop_assert_eq!(inner.bind_session(binding), Ok(()));
                        let mut port = OrderedWorkerPort::new(inner);
                        prop_assert_eq!(port.session_binding(), Some(binding));
                        port.restore_job_seq(job, JobReportSeq::INITIAL);
                        prop_assert_eq!(port.session_binding(), None);

                        let mut clean = OrderedWorkerPort::new(PropInnerWorker::default());
                        prop_assert_eq!(clean.session_binding(), None);
                        prop_assert_eq!(clean.bind_session(binding), Ok(()));
                        prop_assert_eq!(clean.session_binding(), Some(binding));
                    }
                }
            }
        }

        mod retention_state {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn reports_retaining_work_whenever_orderer_or_inner_is_dirty(
                    raw_job in 1u64..=1_000,
                    seq_raw in 1u64..=8,
                    inner_dirty in any::<bool>(),
                ) {
                    if let (Some(job), Some(seq)) =
                        (JobId::try_from_u64(raw_job), JobReportSeq::try_from_u64(seq_raw))
                    {
                        let mut port = OrderedWorkerPort::new(PropInnerWorker {
                            retaining: inner_dirty,
                            ..Default::default()
                        });
                        let expected_before = if inner_dirty {
                            WorkerRetentionState::RetainingWork
                        } else {
                            WorkerRetentionState::Clean
                        };
                        prop_assert_eq!(port.retention_state(), expected_before);
                        port.restore_job_seq(job, seq);
                        prop_assert_eq!(
                            port.retention_state(),
                            WorkerRetentionState::RetainingWork
                        );
                    }
                }
            }
        }

        mod verify_session_binding {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn rejects_dirty_unbound_foreign_own_binding_and_foreign_inner_swaps(
                    raw_job in 1u64..=1_000,
                    salt_a in 1u8..=120,
                    salt_b in 121u8..=250,
                ) {
                    if let Some(job) = JobId::try_from_u64(raw_job) {
                        let sid = SessionId::const_new::<1>();
                        let binding_a = SessionBinding::new(
                            sid,
                            SessionOriginDigest::from_bytes(&[salt_a]),
                        );
                        let binding_b = SessionBinding::new(
                            sid,
                            SessionOriginDigest::from_bytes(&[salt_b]),
                        );
                        let mut dirty = OrderedWorkerPort::new(PropInnerWorker::default());
                        dirty.restore_job_seq(job, JobReportSeq::INITIAL);
                        prop_assert_eq!(
                            dirty.verify_session_binding(binding_a),
                            Err(WorkerSessionError::DirtyUnbound)
                        );

                        let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                        prop_assert_eq!(port.bind_session(binding_a), Ok(()));
                        prop_assert_eq!(port.verify_session_binding(binding_a), Ok(()));
                        prop_assert_eq!(
                            port.verify_session_binding(binding_b),
                            Err(WorkerSessionError::AlreadyBound(binding_a))
                        );

                        let mut foreign = PropInnerWorker::default();
                        prop_assert_eq!(foreign.bind_session(binding_b), Ok(()));
                        *port.inner_mut() = foreign;
                        prop_assert_eq!(
                            port.verify_session_binding(binding_a),
                            Err(WorkerSessionError::AlreadyBound(binding_b))
                        );
                    }
                }
            }
        }

        mod bind_session {
            use super::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn agrees_with_retention_state_preflight_on_dirty_and_foreign_workers(
                    raw_job in 1u64..=1_000,
                    salt_a in 1u8..=120,
                    salt_b in 121u8..=250,
                ) {
                    if let Some(job) = JobId::try_from_u64(raw_job) {
                        let sid = SessionId::const_new::<1>();
                        let binding_a = SessionBinding::new(
                            sid,
                            SessionOriginDigest::from_bytes(&[salt_a]),
                        );
                        let binding_b = SessionBinding::new(
                            sid,
                            SessionOriginDigest::from_bytes(&[salt_b]),
                        );
                        let mut dirty = OrderedWorkerPort::new(PropInnerWorker::default());
                        dirty.restore_job_seq(job, JobReportSeq::INITIAL);
                        prop_assert_eq!(
                            dirty.retention_state(),
                            WorkerRetentionState::RetainingWork
                        );
                        prop_assert_eq!(
                            dirty.bind_session(binding_a),
                            Err(WorkerSessionError::DirtyUnbound)
                        );

                        let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                        prop_assert_eq!(port.bind_session(binding_a), Ok(()));
                        prop_assert_eq!(port.bind_session(binding_a), Ok(()));
                        prop_assert_eq!(
                            port.bind_session(binding_b),
                            Err(WorkerSessionError::AlreadyBound(binding_a))
                        );

                        let mut foreign = PropInnerWorker::default();
                        prop_assert_eq!(foreign.bind_session(binding_b), Ok(()));
                        *port.inner_mut() = foreign;
                        prop_assert_eq!(
                            port.bind_session(binding_a),
                            Err(WorkerSessionError::AlreadyBound(binding_b))
                        );
                    }
                }
            }
        }

        mod session_initial_context {
            use super::*;
            use crate::domain::SessionOriginDigest;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn returns_bound_initial_context(item in any::<u8>()) {
                    let b = SessionBinding::new(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(&[item]),
                    );
                    let Ok(ctx) = Context::try_new(vec![item]) else {
                        return Err(TestCaseError::fail("valid ctx"));
                    };
                    let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                    prop_assert_eq!(port.session_initial_context(), None);
                    prop_assert_eq!(port.bind_session_with_context(b, &ctx), Ok(()));
                    prop_assert_eq!(port.session_initial_context(), Some(&ctx));
                }
            }
        }

        mod verify_session_binding_with_context {
            use super::*;
            use crate::domain::{SessionOriginDigest, WorkerSessionError};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn rejects_colliding_binding_with_distinct_context(a in any::<u8>(), b in any::<u8>()) {
                    prop_assume!(a != b);
                    let binding = SessionBinding::new(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"same"),
                    );
                    let (Ok(ctx_a), Ok(ctx_b)) =
                        (Context::try_new(vec![a]), Context::try_new(vec![b]))
                    else {
                        return Err(TestCaseError::fail("valid ctx"));
                    };
                    let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                    prop_assert_eq!(port.bind_session_with_context(binding, &ctx_a), Ok(()));
                    prop_assert_eq!(port.verify_session_binding_with_context(binding, &ctx_a), Ok(()));
                    prop_assert_eq!(
                        port.verify_session_binding_with_context(binding, &ctx_b),
                        Err(WorkerSessionError::AlreadyBound(binding))
                    );
                }
            }
        }

        mod bind_session_with_context {
            use super::*;
            use crate::domain::{SessionOriginDigest, WorkerSessionError};

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn enforces_exact_context_identity_across_attachments(a in any::<u8>(), b in any::<u8>()) {
                    prop_assume!(a != b);
                    let binding = SessionBinding::new(
                        symbiote_kernel::SessionId::const_new::<1>(),
                        SessionOriginDigest::from_bytes(b"same-bind"),
                    );
                    let (Ok(ctx_a), Ok(ctx_b)) =
                        (Context::try_new(vec![a]), Context::try_new(vec![b]))
                    else {
                        return Err(TestCaseError::fail("valid ctx"));
                    };
                    let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                    prop_assert_eq!(port.bind_session_with_context(binding, &ctx_a), Ok(()));
                    prop_assert_eq!(port.bind_session_with_context(binding, &ctx_a), Ok(()));
                    prop_assert_eq!(
                        port.bind_session_with_context(binding, &ctx_b),
                        Err(WorkerSessionError::AlreadyBound(binding))
                    );
                }
            }
        }

        mod restore_job_report_cursor {
            use super::*;
            use crate::domain::JobReportCursor;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn advances_orderer_cursor_via_trait_method(
                    raw_job in 1u64..=1_000,
                    seq_raw in prop::option::of(1u64..=32),
                ) {
                    let Some(job) = JobId::try_from_u64(raw_job) else {
                        return Err(TestCaseError::fail("valid job"));
                    };
                    let cursor = seq_raw
                        .and_then(JobReportSeq::try_from_u64)
                        .map_or(JobReportCursor::Exhausted, JobReportCursor::Next);
                    let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                    port.restore_job_report_cursor(job, cursor);
                    prop_assert_eq!(port.orderer().next_expected_seq(job), cursor.next_seq());
                }
            }
        }

        mod unacknowledged_report_seq {
            use super::*;
            use crate::domain::JobReportCursor;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(32))]

                #[test]
                fn exposes_polled_sequence_until_acknowledge(
                    raw_job in 1u64..=1_000,
                    seq_raw in 1u64..=32,
                ) {
                    let (Some(job), Some(seq)) =
                        (JobId::try_from_u64(raw_job), JobReportSeq::try_from_u64(seq_raw))
                    else {
                        return Err(TestCaseError::fail("valid job/seq"));
                    };
                    let mut port = OrderedWorkerPort::new(PropInnerWorker::default());
                    port.restore_job_report_cursor(job, JobReportCursor::Next(seq));
                    prop_assert_eq!(port.unacknowledged_report_seq(), None);
                    prop_assert_eq!(
                        port.enqueue_sequenced_report(SequencedWorkerReport {
                            seq,
                            report: WorkerReport::Started { job },
                        }),
                        Ok(())
                    );
                    drop(port.poll_durable_report());
                    prop_assert_eq!(port.unacknowledged_report_seq(), Some(seq));
                    port.acknowledge_report(job);
                    prop_assert_eq!(port.unacknowledged_report_seq(), None);
                }
            }
        }

        mod next_job_deadline {
            use super::*;

            mod item {
                use super::*;

                proptest! {
                    #[test]
                    fn forwards_any_optional_deadline_from_inner_worker(
                        raw_deadline in prop::option::of(any::<u64>()),
                    ) {
                        let expected = raw_deadline.map(symbiote_kernel::EpochMillis::from_millis);
                        let port = OrderedWorkerPort::new(PropDeadlineWorker {
                            deadline: expected,
                            now_epoch: None,
                        });
                        let target = JobDeadlineTarget {
                            scope: symbiote_kernel::ROOT_SCOPE_ID,
                            transition: symbiote_petri::TransitionId::const_new::<1>(),
                            capability: CapabilityId::const_new::<1>(),
                        };
                        prop_assert_eq!(port.next_job_deadline(target), expected);
                    }
                }
            }
        }

        mod current_epoch_millis {
            use super::*;

            mod item {
                use super::*;

                proptest! {
                    #[test]
                    fn forwards_any_optional_epoch_from_inner_worker(
                        raw_epoch in prop::option::of(any::<u64>()),
                    ) {
                        let expected = raw_epoch.map(symbiote_kernel::EpochMillis::from_millis);
                        let port = OrderedWorkerPort::new(PropDeadlineWorker {
                            deadline: None,
                            now_epoch: expected,
                        });
                        prop_assert_eq!(port.current_epoch_millis(), expected);
                    }
                }
            }
        }
    }
}

mod worker_complete_contracts {
    use std::collections::VecDeque;

    use symbiote_context::EffectiveInput;
    use symbiote_event_log::EventId;
    use symbiote_kernel::{ROOT_SCOPE_ID, SessionId, SteeringGuidance};
    use symbiote_petri::TransitionId;

    use super::super::{
        DrainSequencedAction, JobReportSequencer, MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
        OrderedWorkerPort, PerJobReportOrderer, ProducerProvenance, ReportOrderError,
        WorkerSessionContextSlot, classify_drain_enqueue_outcome, ownership_among, retention_of,
    };
    use super::*;
    use crate::domain::SessionOriginDigest;

    #[derive(Default)]
    struct MockSequencedWorker {
        sequenced: VecDeque<SequencedWorkerReport<String>>,
        cancels: Vec<(JobId, CancelSignal)>,
        guidance: Vec<(JobId, Vec<SteeringGuidance>)>,
        acks: Vec<JobId>,
        session: WorkerSessionContextSlot<String>,
        retaining: bool,
        fail_dispatch: bool,
    }

    impl WorkerPort<String> for MockSequencedWorker {
        fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
            if self.fail_dispatch {
                Err(WorkerError::DispatchRejected("unavailable".to_owned()))
            } else {
                Ok(())
            }
        }
        fn send_cancel(&mut self, job: JobId, signal: CancelSignal) {
            self.cancels.push((job, signal));
        }
        fn poll_report(&mut self) -> Option<WorkerReport<String>> {
            self.sequenced.pop_front().map(|s| s.report)
        }
        fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
            self.sequenced.front().map(|s| s.report.clone())
        }
        fn poll_sequenced_report(&mut self) -> Option<SequencedWorkerReport<String>> {
            self.sequenced.front().cloned()
        }
        fn acknowledge_report(&mut self, job: JobId) {
            self.acks.push(job);
            if self.sequenced.front().is_some_and(|s| s.report.job_id() == job) {
                drop(self.sequenced.pop_front());
            }
        }
        fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
            self.sequenced.front().map(|s| s.report.clone())
        }
        fn unacknowledged_report_seq(&self) -> Option<JobReportSeq> {
            self.sequenced.front().map(|s| s.seq)
        }
        fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
            ownership_among(&mut self.sequenced.iter().map(|s| s.report.job_id()), job)
        }
        fn next_job_deadline(
            &self,
            _target: JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn producer_provenance(&self, _job: &DispatchedJob<String>) -> ProducerProvenance {
            ProducerProvenance::Synthetic
        }
        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }
        fn session_binding(&self) -> Option<SessionBinding> {
            self.session.binding()
        }
        fn retention_state(&self) -> WorkerRetentionState {
            if self.retaining {
                WorkerRetentionState::RetainingWork
            } else {
                retention_of(&mut self.sequenced.iter().map(|s| s.report.job_id()))
            }
        }
        fn verify_session_binding(
            &self,
            expected: SessionBinding,
        ) -> Result<(), WorkerSessionError> {
            verify_worker_session_binding(self.session_binding(), self.retention_state(), expected)
        }
        fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
            self.session.bind_or_verify_binding_with_state(binding, self.retention_state())
        }
        fn session_initial_context(&self) -> Option<&Context<String>> {
            self.session.initial_context()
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
            self.session.bind_or_verify_with_state(binding, initial_context, self.retention_state())
        }
        fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: JobReportCursor) {}
        fn deliver_steering_guidance(&mut self, job: JobId, guidance: &[SteeringGuidance]) {
            self.guidance.push((job, guidance.to_vec()));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn helpers_sequencer_orderer_context_slot_and_ordered_port_enforce_contracts(
            seed in any::<u64>(),
            raw_job in 1u64..=100,
        ) {
            let Some(j1) = JobId::try_from_u64(raw_job) else {
                return Ok(());
            };
            let j2 = JobId::const_new::<201>();

            // CancelSignal::cancel_event, ownership_among, retention_of, WorkerReport::is_terminal.
            prop_assert_eq!(CancelSignal::FenceRetired.cancel_event(), None);
            prop_assert_eq!(CancelSignal::Interrupted.cancel_event(), None);
            if let Ok(ev) = EventId::try_new(1, 1) {
                prop_assert_eq!(CancelSignal::Requested(ev).cancel_event(), Some(ev));
                let reports: [WorkerReport<String>; 8] = [
                    WorkerReport::Started { job: j1 },
                    WorkerReport::InDoubt { job: j1 },
                    WorkerReport::Reconciled { job: j1 },
                    WorkerReport::RetryEvidence {
                        job: j1,
                        evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
                    },
                    WorkerReport::CancelAcknowledged { job: j1, cancel_event: ev },
                    WorkerReport::Succeeded {
                        job: j1,
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: Vec::new(),
                        expansion: None,
                    },
                    WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut },
                    WorkerReport::LateNotification { job: j1, detail: "late".to_owned() },
                ];
                for rep in &reports {
                    let expected_term =
                        matches!(rep, WorkerReport::Succeeded { .. } | WorkerReport::Failed { .. });
                    prop_assert_eq!(rep.is_terminal(), expected_term);
                }
            }
            prop_assert_eq!(ownership_among(&mut [j1].into_iter(), j1), WorkerJobOwnership::Owned);
            prop_assert_eq!(ownership_among(&mut [j1].into_iter(), j2), WorkerJobOwnership::Unknown);
            prop_assert_eq!(retention_of(&mut core::iter::empty()), WorkerRetentionState::Clean);
            prop_assert_eq!(retention_of(&mut [j1].into_iter()), WorkerRetentionState::RetainingWork);

            // JobReportSequencer full lifecycle (new, register, restore_cursor, next_seq, Exhausted, prune).
            let mut seqr = JobReportSequencer::new();
            prop_assert!(seqr.is_empty());
            prop_assert_eq!(seqr.next_expected(j1), None);
            seqr.register_job(j1);
            prop_assert!(!seqr.is_empty());
            prop_assert_eq!(seqr.next_expected(j1), Some(JobReportSeq::INITIAL));
            seqr.restore_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<5>()));
            seqr.restore_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
            prop_assert_eq!(seqr.next_expected(j1), Some(JobReportSeq::const_new::<5>()));
            prop_assert_eq!(seqr.next_seq(j1, false), Some(JobReportSeq::const_new::<5>()));
            prop_assert_eq!(seqr.next_expected(j1), Some(JobReportSeq::const_new::<6>()));
            prop_assert_eq!(seqr.next_seq(j1, true), Some(JobReportSeq::const_new::<6>()));
            prop_assert!(seqr.is_empty());
            seqr.restore_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<3>()));
            seqr.restore_cursor(j1, JobReportCursor::Exhausted);
            seqr.restore_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<10>()));
            prop_assert_eq!(seqr.next_expected(j1), None);
            prop_assert_eq!(seqr.next_seq(j1, false), None);

            // classify_drain_enqueue_outcome exhaustive match.
            prop_assert_eq!(classify_drain_enqueue_outcome(Ok(()), true), DrainSequencedAction::Stop);
            prop_assert_eq!(
                classify_drain_enqueue_outcome(Ok(()), false),
                DrainSequencedAction::AckAndContinue
            );
            prop_assert_eq!(
                classify_drain_enqueue_outcome(
                    Err(ReportOrderError::StaleReportSeq {
                        job: j1,
                        expected: JobReportSeq::const_new::<2>(),
                        received: JobReportSeq::const_new::<1>(),
                    }),
                    false,
                ),
                DrainSequencedAction::AckAndContinue
            );
            prop_assert_eq!(
                classify_drain_enqueue_outcome(
                    Err(ReportOrderError::DuplicateBufferedSeq {
                        job: j1,
                        seq: JobReportSeq::const_new::<3>(),
                    }),
                    false,
                ),
                DrainSequencedAction::AckAndContinue
            );
            for stop_err in [
                ReportOrderError::UndispatchedJob { job: j1 },
                ReportOrderError::SequenceExhausted { job: j1 },
                ReportOrderError::BufferLimitExceeded {
                    job: j1,
                    max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
                },
            ] {
                prop_assert_eq!(
                    classify_drain_enqueue_outcome(Err(stop_err), false),
                    DrainSequencedAction::Stop
                );
            }

            // PerJobReportOrderer: default, restore_job_cursor (already-covered, Next<=current,
            // Next>current retiring unacked/ready and releasing contiguous buffered, Exhausted),
            // poll_sequenced (unacked/ready/empty), acknowledge wrong/right, has_pending_for_job,
            // has_any_pending, and SequenceExhausted.
            let mut ord = PerJobReportOrderer::<String>::default();
            ord.register_job(j1);
            // Already-covered when last_acknowledged is None and cursor == INITIAL.
            ord.restore_job_cursor(j1, JobReportCursor::INITIAL);
            // Enqueue seq 1 & seq 2 & seq 4 (buffered), poll seq 1 durably so unacknowledged is Some.
            prop_assert_eq!(
                ord.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job: j1 },
                }),
                Ok(())
            );
            prop_assert_eq!(
                ord.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::InDoubt { job: j1 },
                }),
                Ok(())
            );
            prop_assert_eq!(
                ord.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<4>(),
                    report: WorkerReport::Reconciled { job: j1 },
                }),
                Ok(())
            );
            prop_assert!(ord.poll_durable().is_some());
            // Wrong-job acknowledge is a no-op; unacknowledged stays present.
            ord.acknowledge(j2);
            prop_assert!(ord.has_pending_for_job(j1));
            prop_assert!(!ord.has_pending_for_job(j2));
            // Advance cursor to Next(4): retires unacked(1) & ready(2), releases buffered(4) into ready!
            ord.restore_job_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<4>()));
            prop_assert_eq!(ord.unacknowledged_seq(), None);
            prop_assert!(ord.has_pending_for_job(j1));
            // Restore with cursor <= current (Next(2)) after already advancing to Next(5).
            ord.restore_job_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
            // poll_sequenced drains ready(4), and on empty returns None.
            let polled_4 = ord.poll_sequenced();
            prop_assert_eq!(polled_4.map(|s| s.seq), Some(JobReportSeq::const_new::<4>()));
            prop_assert_eq!(ord.poll_sequenced(), None);
            // Buffer a future report (seq 6) when ready & unacked are empty -> has_pending_for_job & has_any_pending true via buffered.
            prop_assert_eq!(
                ord.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<6>(),
                    report: WorkerReport::InDoubt { job: j1 },
                }),
                Ok(())
            );
            prop_assert!(ord.has_pending_for_job(j1));
            prop_assert!(ord.has_any_pending());
            // Restore Exhausted clears buffered and marks next_expected = None; subsequent restore Next(2) returns early.
            ord.restore_job_cursor(j1, JobReportCursor::Exhausted);
            ord.restore_job_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
            // Another job with cursor Exhausted via restore_job_cursor when next_expected is None.
            ord.register_job(j2);
            ord.restore_job_cursor(j2, JobReportCursor::Exhausted);
            prop_assert_eq!(
                ord.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job: j2 },
                }),
                Err(ReportOrderError::SequenceExhausted { job: j2 })
            );
            // Force next_expected <= current branch when last_acknowledged < cursor (seq 1 & 2 queued, unacked, cursor Next(2) when next_expected is 3).
            let j3 = JobId::const_new::<202>();
            ord.register_job(j3);
            prop_assert_eq!(
                ord.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<1>(),
                    report: WorkerReport::Started { job: j3 },
                }),
                Ok(())
            );
            prop_assert_eq!(
                ord.enqueue(SequencedWorkerReport {
                    seq: JobReportSeq::const_new::<2>(),
                    report: WorkerReport::InDoubt { job: j3 },
                }),
                Ok(())
            );
            // next_expected == 3, last_acknowledged == None -> cursor Next(2) retires ready(1) and exits on `next_expected <= current`.
            ord.restore_job_cursor(j3, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
            // poll_durable then poll_sequenced consumes unacknowledged slot directly.
            prop_assert!(ord.poll_durable().is_some());
            prop_assert_eq!(ord.poll_sequenced().map(|s| s.seq), Some(JobReportSeq::const_new::<2>()));

            // WorkerSessionContextSlot & verify_worker_session_context_match branches.
            let b1 = SessionBinding::new(SessionId::const_new::<1>(), SessionOriginDigest::from_u128(u128::from(seed)));
            let b2 = SessionBinding::new(SessionId::const_new::<2>(), SessionOriginDigest::from_u128(u128::from(seed).wrapping_add(1)));
            let ctx1 = Context::try_new(vec!["a".to_owned()]).unwrap_or_default();
            let ctx2 = Context::try_new(vec!["b".to_owned()]).unwrap_or_default();
            let mut slot = WorkerSessionContextSlot::<String>::default();
            prop_assert_eq!(
                slot.verify_with_state(b1, &ctx1, WorkerRetentionState::RetainingWork),
                Err(WorkerSessionError::DirtyUnbound)
            );
            // Legacy binding without initial context: ok when clean & matching, err when dirty or mismatching.
            prop_assert_eq!(slot.bind_or_verify_binding_with_state(b1, WorkerRetentionState::Clean), Ok(()));
            prop_assert_eq!(slot.verify_with_state(b1, &ctx1, WorkerRetentionState::Clean), Ok(()));
            prop_assert_eq!(
                slot.verify_with_state(b1, &ctx1, WorkerRetentionState::RetainingWork),
                Err(WorkerSessionError::AlreadyBound(b1))
            );
            prop_assert_eq!(
                slot.verify_with_state(b2, &ctx1, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b1))
            );
            // Upgrade to full context binding, then verify match, binding mismatch & context mismatch.
            prop_assert_eq!(slot.bind_or_verify_with_state(b1, &ctx1, WorkerRetentionState::Clean), Ok(()));
            prop_assert_eq!(slot.verify_with_state(b1, &ctx1, WorkerRetentionState::RetainingWork), Ok(()));
            prop_assert_eq!(
                slot.verify_with_state(b2, &ctx1, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b1))
            );
            prop_assert_eq!(
                slot.verify_with_state(b1, &ctx2, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b1))
            );
            prop_assert_eq!(
                verify_worker_session_binding(None, WorkerRetentionState::RetainingWork, b1),
                Err(WorkerSessionError::DirtyUnbound)
            );
            prop_assert_eq!(
                verify_worker_session_context_match(Ok(()), None, false, b1),
                Err(WorkerSessionError::AlreadyBound(b1))
            );
            prop_assert_eq!(
                verify_worker_session_context_match(Err(WorkerSessionError::DirtyUnbound), None, true, b1),
                Err(WorkerSessionError::DirtyUnbound)
            );

            // PerJobReportOrderer edge invariants: cross-job unacknowledged isolation,
            // exhausted cursor restore, MAX-boundary flush loop exit, duplicate/overflow buffer errors,
            // and has_ready_or_unacknowledged while unacknowledged is occupied.
            if let Some(j2) = JobId::try_from_u64(j1.as_u64().saturating_add(1).max(2)) {
                let mut ord = PerJobReportOrderer::<u8>::new();
                ord.register_job(j2);
                // Cross-job unacknowledged isolation during restore_job_cursor.
                prop_assert_eq!(
                    ord.enqueue(SequencedWorkerReport {
                        seq: JobReportSeq::const_new::<1>(),
                        report: WorkerReport::Started { job: j2 },
                    }),
                    Ok(())
                );
                prop_assert_eq!(ord.poll_durable(), Some(WorkerReport::Started { job: j2 }));
                prop_assert!(ord.has_ready_or_unacknowledged());
                ord.restore_job_cursor(j1, JobReportCursor::Next(JobReportSeq::const_new::<2>()));
                prop_assert_eq!(ord.unacknowledged_report(), Some(WorkerReport::Started { job: j2 }));
                ord.acknowledge(j2);
                // Exhausted next_expected with lagging last_acknowledged returns early on restore.
                if let Some(max_minus_1) = JobReportSeq::try_from_u64(JobReportSeq::MAX.as_u64() - 1) {
                    let mut ord_max = PerJobReportOrderer::<u8>::new();
                    ord_max.restore_job_cursor(j1, JobReportCursor::Next(max_minus_1));
                    prop_assert_eq!(
                        ord_max.enqueue(SequencedWorkerReport {
                            seq: max_minus_1,
                            report: WorkerReport::Started { job: j1 },
                        }),
                        Ok(())
                    );
                    prop_assert_eq!(
                        ord_max.enqueue(SequencedWorkerReport {
                            seq: JobReportSeq::MAX,
                            report: WorkerReport::InDoubt { job: j1 },
                        }),
                        Ok(())
                    );
                    // Now next_expected is None, last_acknowledged is MAX - 2; restoring Next(MAX) hits `let Some(current) = ... else { return; }`.
                    ord_max.restore_job_cursor(j1, JobReportCursor::Next(JobReportSeq::MAX));
                    // Also test flushing buffered MAX directly so `while let Some(next_seq) = next_cursor` exits with None.
                    let mut ord_flush_max = PerJobReportOrderer::<u8>::new();
                    ord_flush_max.restore_job_cursor(j1, JobReportCursor::Next(max_minus_1));
                    prop_assert_eq!(
                        ord_flush_max.enqueue(SequencedWorkerReport {
                            seq: JobReportSeq::MAX,
                            report: WorkerReport::InDoubt { job: j1 },
                        }),
                        Ok(())
                    );
                    ord_flush_max.restore_job_cursor(j1, JobReportCursor::Next(JobReportSeq::MAX));
                    prop_assert!(ord_flush_max.has_ready_or_unacknowledged());
                }
                // DuplicateBufferedSeq & BufferLimitExceeded invariants.
                let mut ord_buf = PerJobReportOrderer::<u8>::new();
                ord_buf.register_job(j1);
                let dup_seq = JobReportSeq::const_new::<2>();
                prop_assert_eq!(
                    ord_buf.enqueue(SequencedWorkerReport {
                        seq: dup_seq,
                        report: WorkerReport::InDoubt { job: j1 },
                    }),
                    Ok(())
                );
                prop_assert_eq!(
                    ord_buf.enqueue(SequencedWorkerReport {
                        seq: dup_seq,
                        report: WorkerReport::InDoubt { job: j1 },
                    }),
                    Err(ReportOrderError::DuplicateBufferedSeq { job: j1, seq: dup_seq })
                );
                for offset in 3u64..=(MAX_OUT_OF_ORDER_REPORTS_PER_JOB as u64 + 1) {
                    if let Some(s) = JobReportSeq::try_from_u64(offset) {
                        prop_assert_eq!(
                            ord_buf.enqueue(SequencedWorkerReport {
                                seq: s,
                                report: WorkerReport::InDoubt { job: j1 },
                            }),
                            Ok(())
                        );
                    }
                }
                if let Some(overflow_seq) =
                    JobReportSeq::try_from_u64(MAX_OUT_OF_ORDER_REPORTS_PER_JOB as u64 + 2)
                {
                    prop_assert_eq!(
                        ord_buf.enqueue(SequencedWorkerReport {
                            seq: overflow_seq,
                            report: WorkerReport::InDoubt { job: j1 },
                        }),
                        Err(ReportOrderError::BufferLimitExceeded {
                            job: j1,
                            max: MAX_OUT_OF_ORDER_REPORTS_PER_JOB,
                        })
                    );
                }
            }

            // OrderedWorkerPort propagates inner bind_session_with_context failure cleanly.
            let mut prebound_inner = MockSequencedWorker::default();
            prop_assert_eq!(prebound_inner.bind_session_with_context(b1, &ctx1), Ok(()));
            let mut prebound_port = OrderedWorkerPort::new(prebound_inner);
            prop_assert_eq!(
                prebound_port.bind_session_with_context(b2, &ctx2),
                Err(WorkerSessionError::AlreadyBound(b1))
            );

            // OrderedWorkerPort full WorkerPort forwarding, dispatch_with_guidance default, drain_inner_sequenced,
            // inner/into_inner, send_cancel, poll_report, poll_sequenced_report, producer_provenance,
            // steered_producer_provenance, deliver_steering_guidance, and session binding/context guards.
            let sample_job = DispatchedJob {
                job_id: j1,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            };
            let mut raw_mock = MockSequencedWorker::default();
            if let Ok(g) = SteeringGuidance::try_new("guide".to_owned()) {
                prop_assert_eq!(raw_mock.dispatch_with_guidance(sample_job.clone(), &[]), Ok(()));
                prop_assert_eq!(raw_mock.dispatch_with_guidance(sample_job.clone(), core::slice::from_ref(&g)), Ok(()));
                prop_assert_eq!(raw_mock.guidance.len(), 1);
            }

            let mut port = OrderedWorkerPort::new(MockSequencedWorker::default());
            prop_assert_eq!(port.inner().cancels.len(), 0);
            prop_assert_eq!(port.session_binding(), None);
            prop_assert_eq!(port.session_initial_context(), None);
            prop_assert_eq!(port.retention_state(), WorkerRetentionState::Clean);
            prop_assert_eq!(port.verify_session_binding(b1), Ok(()));
            prop_assert_eq!(port.verify_session_binding_with_context(b1, &ctx1), Ok(()));
            prop_assert_eq!(port.producer_provenance(&sample_job), ProducerProvenance::Synthetic);
            prop_assert_eq!(port.steered_producer_provenance(&sample_job, &[]), ProducerProvenance::Synthetic);

            // Bind session with context while clean, then verify match, mismatch & dirty orderer paths.
            prop_assert_eq!(port.bind_session_with_context(b1, &ctx1), Ok(()));
            prop_assert_eq!(port.session_binding(), Some(b1));
            prop_assert_eq!(port.session_initial_context(), Some(&ctx1));
            prop_assert_eq!(port.verify_session_binding(b1), Ok(()));
            prop_assert_eq!(port.verify_session_binding(b2), Err(WorkerSessionError::AlreadyBound(b1)));
            prop_assert_eq!(port.bind_session(b2), Err(WorkerSessionError::AlreadyBound(b1)));
            prop_assert_eq!(port.bind_session(b1), Ok(()));

            // Dispatch & exercise send_cancel, deliver_steering_guidance, poll_report, poll_sequenced_report, drain_inner_sequenced.
            prop_assert_eq!(port.dispatch(sample_job.clone()), Ok(()));
            prop_assert_eq!(port.dispatch_with_guidance(sample_job.clone(), &[]), Ok(()));
            prop_assert_eq!(port.retention_state(), WorkerRetentionState::RetainingWork);
            port.send_cancel(j1, CancelSignal::FenceRetired);
            port.deliver_steering_guidance(j1, &[]);
            port.inner_mut().sequenced.push_back(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<2>(),
                report: WorkerReport::InDoubt { job: j1 },
            });
            port.inner_mut().sequenced.push_back(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<1>(),
                report: WorkerReport::Started { job: j1 },
            });
            // poll_report drains seq 2 (AckAndContinue) then seq 1 (Stop -> ready), returns Started.
            prop_assert_eq!(port.poll_report(), Some(WorkerReport::Started { job: j1 }));
            // Next report (seq 2) is already in orderer.ready -> calling poll_report hits the
            // fast-path when orderer already has ready work (without draining inner).
            prop_assert_eq!(port.poll_report(), Some(WorkerReport::InDoubt { job: j1 }));
            // Also verify poll_sequenced_report returns ready work directly without draining inner.
            port.inner_mut().sequenced.push_back(SequencedWorkerReport {
                seq: JobReportSeq::const_new::<3>(),
                report: WorkerReport::Reconciled { job: j1 },
            });
            prop_assert_eq!(
                port.poll_sequenced_report().map(|s| s.seq),
                Some(JobReportSeq::const_new::<3>())
            );
            prop_assert_eq!(port.poll_report(), None);
            prop_assert_eq!(port.poll_sequenced_report(), None);

            // Unbound OrderedWorkerPort with dirty orderer rejects session_binding/verify/bind/session_initial_context.
            let mut dirty_unbound = OrderedWorkerPort::new(MockSequencedWorker::default());
            prop_assert_eq!(dirty_unbound.dispatch(sample_job.clone()), Ok(()));
            prop_assert_eq!(dirty_unbound.session_binding(), None);
            prop_assert_eq!(dirty_unbound.session_initial_context(), None);
            prop_assert_eq!(
                dirty_unbound.verify_session_binding(b1),
                Err(WorkerSessionError::DirtyUnbound)
            );
            prop_assert_eq!(
                dirty_unbound.bind_session(b1),
                Err(WorkerSessionError::DirtyUnbound)
            );
            prop_assert_eq!(
                dirty_unbound.verify_session_binding_with_context(b1, &ctx1),
                Err(WorkerSessionError::DirtyUnbound)
            );
            prop_assert_eq!(
                dirty_unbound.bind_session_with_context(b1, &ctx1),
                Err(WorkerSessionError::DirtyUnbound)
            );
            // dispatch & dispatch_with_guidance error propagation when inner fails.
            let mut failing_inner = MockSequencedWorker { fail_dispatch: true, ..MockSequencedWorker::default() };
            let mut fail_port = OrderedWorkerPort::new(failing_inner);
            let expected_err = Err(WorkerError::DispatchRejected("unavailable".to_owned()));
            prop_assert_eq!(fail_port.dispatch(sample_job.clone()), expected_err.clone());
            prop_assert_eq!(fail_port.dispatch_with_guidance(sample_job, &[]), expected_err);
            failing_inner = fail_port.into_inner();
            prop_assert!(failing_inner.fail_dispatch);
        }
    }
}
